mod agent_management;
mod backend_management;
mod channel_management;
mod channels;
mod compact_management;
mod config_inspect;
mod config_schema;
mod config_validation;
mod cron;
mod cron_management;
mod daemon_config;
mod daemon_runtime;
mod hook_management;
mod http_management;
mod httpserver;
mod lsp_management;
mod management_capabilities;
mod mcp_management;
mod mcp_server;
mod mcp_server_management;
mod memory_management;
mod model_management;
mod role_management;
mod skill_management;
mod tool_management;
mod trace_management;
mod vault_management;

use crate::channel_management::ChannelManager;
use crate::channels::{
    build_feishu_runtime, build_telegram_runtime, FeishuConfig, FeishuEventTransport,
    FeishuWebsocketMessageHandler, FeishuWebsocketService, TelegramConfig,
    TelegramPollingMessageHandler, TelegramPollingService,
};
use crate::config_inspect::ConfigInspectOverrides;
use crate::cron::scheduler::CronScheduler;
use crate::daemon_config::{resolve_config_path, DaemonConfig};
use crate::daemon_runtime::ConfiguredRuntimeResolver;
use crate::httpserver::{
    apply_loopback_host_guard,
    create_router_with_channel_runtimes_control_plane_and_timeout_and_auth,
    create_router_with_control_plane_and_auth, dashboard_router, ChannelRouterOptions,
    ChannelRuntimeProcessor, DashboardState, HttpBearerAuthConfig, HttpSecurityPolicy,
};
use crate::mcp_server::create_mcp_router;
use anyhow::{bail, Context, Result};
use futures_util::future::BoxFuture;
use std::env;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;
use xiaoo_shared::backend::{BackendManager, ProcessGroupCleanupGuard};
use xiaoo_shared::config::defaults;
use xiaoo_shared::gateway::{
    AppBootstrap, InMemorySessionStore, McpMemoryAutomation, ReaperPolicy, SessionStore,
};

#[tokio::main]
async fn main() -> Result<()> {
    let _cleanup_guard = ProcessGroupCleanupGuard;

    let cli = Cli::parse(env::args().skip(1))?;
    // 持有到 main 返回：guard 被 drop 时 tracing 才把文件缓冲刷盘。
    let _log_guard = init_tracing(cli.log_file.clone())?;
    if cli.help {
        print_usage();
        return Ok(());
    }
    match cli.action {
        CliAction::ValidateConfig => return validate_config(cli.config),
        CliAction::ConfigSchema => {
            println!("{}", config_schema::config_schema());
            return Ok(());
        }
        CliAction::ConfigProviders => {
            println!(
                "{}",
                serde_json::json!({
                    "schema_version": 1,
                    "providers": xiaoo_api::llm::provider_catalog(),
                })
            );
            return Ok(());
        }
        CliAction::ConfigInspect => {
            let config_path = resolve_config_path(cli.config)?;
            let report = config_inspect::inspect_config_file(
                &config_path,
                &ConfigInspectOverrides {
                    daemon_host: cli.host,
                    daemon_port: cli.port,
                    no_dashboard: cli.no_dashboard,
                    dashboard_host: cli.dashboard_host,
                    dashboard_port: cli.dashboard_port,
                    bearer_token_env: cli.bearer_token_env,
                },
            );
            println!("{}", serde_json::to_string(&report)?);
            return if report.valid {
                Ok(())
            } else {
                bail!("configuration inspection found validation errors")
            };
        }
        CliAction::ConfigTestModel => {
            let config_path = resolve_config_path(cli.config)?;
            let profile_id = cli
                .profile
                .as_deref()
                .context("config test-model requires --profile <id>")?;
            let report = model_management::test_model_connection(&config_path, profile_id).await?;
            println!("{}", serde_json::to_string(&report)?);
            return if report.success {
                Ok(())
            } else {
                bail!("model connection test failed")
            };
        }
        CliAction::ConfigModels => {
            let config_path = resolve_config_path(cli.config)?;
            let profile_id = cli
                .profile
                .as_deref()
                .context("config models requires --profile <id>")?;
            let report = model_management::list_model_catalog(&config_path, profile_id).await?;
            println!("{}", serde_json::to_string(&report)?);
            return if report.success {
                Ok(())
            } else {
                bail!("model catalog request failed")
            };
        }
        CliAction::ConfigRoles => {
            let config_path = resolve_config_path(cli.config)?;
            println!(
                "{}",
                serde_json::to_string(&role_management::role_catalog(&config_path)?)?
            );
            return Ok(());
        }
        CliAction::ConfigAgents => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&agent_management::agent_catalog(&config)?)?
            );
            return Ok(());
        }
        CliAction::ConfigTestAgent => {
            let config_path = resolve_config_path(cli.config)?;
            let agent_id = cli
                .agent
                .as_deref()
                .context("config test-agent requires --agent <id>")?;
            let config = DaemonConfig::load_from(&config_path)?;
            let report = agent_management::test_agent_startup(&config, agent_id).await;
            println!("{}", serde_json::to_string(&report)?);
            return Ok(());
        }
        CliAction::ConfigTools => {
            let config_path = resolve_config_path(cli.config)?;
            let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let config = DaemonConfig::load_with_mcp_config(
                &config_path,
                cli.mcp_config.as_deref(),
                &workspace,
                dirs::home_dir().as_deref(),
            )?;
            println!(
                "{}",
                serde_json::to_string(&tool_management::tool_catalog(&config, &workspace).await?)?
            );
            return Ok(());
        }
        CliAction::ConfigCustomTools => {
            let config_path = resolve_config_path(cli.config)?;
            let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let config = DaemonConfig::load_from(&config_path)?;
            let supported = config
                .server_operation_backend()
                .is_none_or(|backend| backend.kind != "e2b");
            println!(
                "{}",
                serde_json::to_string(&xiaoo_shared::custom_tool_support::custom_tool_catalog(
                    Some(&workspace),
                    dirs::home_dir().as_deref(),
                    supported,
                ))?
            );
            return Ok(());
        }
        CliAction::ConfigRenderCustomTool => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            let draft = serde_json::from_str::<
                xiaoo_shared::custom_tool_support::DeclarativeToolDraft,
            >(&input)
            .context("failed to parse custom tool draft JSON from stdin")?;
            println!(
                "{}",
                serde_json::to_string(&xiaoo_shared::custom_tool_support::render_custom_tool(
                    draft
                ))?
            );
            return Ok(());
        }
        CliAction::ConfigTestCustomTool => {
            let config_path = resolve_config_path(cli.config)?;
            let manifest = cli
                .manifest
                .as_deref()
                .context("config test-custom-tool requires --manifest <path>")?;
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            let input = serde_json::from_str(&input)
                .context("failed to parse custom tool input JSON from stdin")?;
            let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let config = DaemonConfig::load_from(&config_path)?;
            let supported = config
                .server_operation_backend()
                .is_none_or(|backend| backend.kind != "e2b");
            let report = xiaoo_shared::custom_tool_support::test_custom_tool(
                &workspace,
                dirs::home_dir().as_deref(),
                manifest,
                input,
                supported,
                cli.allow_effects,
            )
            .await;
            println!("{}", serde_json::to_string(&report)?);
            return Ok(());
        }
        CliAction::ConfigSkills => {
            let config_path = resolve_config_path(cli.config)?;
            let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&skill_management::skill_catalog(&config, &workspace))?
            );
            return Ok(());
        }
        CliAction::ConfigHooks => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&hook_management::hook_catalog(&config)?)?
            );
            return Ok(());
        }
        CliAction::ConfigTestHook => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            let hooker = cli
                .hooker
                .context("config test-hook requires --hooker <id>")?;
            println!(
                "{}",
                serde_json::to_string(&hook_management::test_hook(&config, &hooker).await?)?
            );
            return Ok(());
        }
        CliAction::ConfigMcp => {
            let config_path = resolve_config_path(cli.config)?;
            let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let home = dirs::home_dir();
            let json_config_path = xiaoo_shared::mcp_support::resolve_json_config_path(
                cli.mcp_config.as_deref(),
                &workspace,
                home.as_deref(),
            );
            let config = DaemonConfig::load_with_mcp_config(
                &config_path,
                cli.mcp_config.as_deref(),
                &workspace,
                home.as_deref(),
            )?;
            println!(
                "{}",
                serde_json::to_string(
                    &mcp_management::mcp_catalog(&config, json_config_path.as_deref()).await
                )?
            );
            return Ok(());
        }
        CliAction::ConfigLsp => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&lsp_management::lsp_catalog(&config))?
            );
            return Ok(());
        }
        CliAction::ConfigInstallLsp => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            let server = cli
                .server
                .context("config install-lsp requires --server <id>")?;
            println!(
                "{}",
                serde_json::to_string(&lsp_management::install_lsp(&config, &server).await)?
            );
            return Ok(());
        }
        CliAction::ConfigTestLsp => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            let server = cli
                .server
                .context("config test-lsp requires --server <id>")?;
            let workspace = cli
                .workspace
                .unwrap_or(std::env::current_dir().context("failed to resolve current directory")?);
            println!(
                "{}",
                serde_json::to_string(
                    &lsp_management::test_lsp(&config, &server, &workspace).await
                )?
            );
            return Ok(());
        }
        CliAction::ConfigMcpServer => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&mcp_server_management::mcp_server_report(&config))?
            );
            return Ok(());
        }
        CliAction::ConfigMemory => {
            let config_path = resolve_config_path(cli.config)?;
            let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let home = dirs::home_dir();
            let config = DaemonConfig::load_with_mcp_config(
                &config_path,
                cli.mcp_config.as_deref(),
                &workspace,
                home.as_deref(),
            )?;
            println!(
                "{}",
                serde_json::to_string(&memory_management::memory_automation_report(&config).await)?
            );
            return Ok(());
        }
        CliAction::ConfigMemoryQueue => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            let action = cli
                .memory_queue_action
                .context("config memory-queue requires an action")?;
            println!(
                "{}",
                serde_json::to_string(
                    &memory_management::memory_queue_action_report(&config, action).await
                )?
            );
            return Ok(());
        }
        CliAction::ConfigCompact => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&compact_management::compact_report(&config))?
            );
            return Ok(());
        }
        CliAction::ConfigBackend => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&backend_management::backend_report(&config))?
            );
            return Ok(());
        }
        CliAction::ConfigChannels => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&channel_management::channel_report(&config))?
            );
            return Ok(());
        }
        CliAction::ConfigHttp => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&http_management::http_report(
                    &config,
                    &ConfigInspectOverrides {
                        daemon_host: cli.host,
                        daemon_port: cli.port,
                        no_dashboard: cli.no_dashboard,
                        dashboard_host: cli.dashboard_host,
                        dashboard_port: cli.dashboard_port,
                        bearer_token_env: cli.bearer_token_env,
                    },
                ))?
            );
            return Ok(());
        }
        CliAction::ConfigTrace => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&trace_management::trace_report(&config))?
            );
            return Ok(());
        }
        CliAction::ConfigVault => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&vault_management::vault_report(&config))?
            );
            return Ok(());
        }
        CliAction::ConfigSetSecret => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            let environment = cli
                .environment
                .as_deref()
                .context("config set-secret requires --environment <name>")?;
            vault_management::ensure_environment_is_referenced(&config, environment)?;
            let mut secret = String::new();
            std::io::stdin().read_to_string(&mut secret)?;
            while secret.ends_with(['\n', '\r']) {
                secret.pop();
            }
            if secret.is_empty() {
                bail!("secret value must not be empty");
            }
            xiaoo_shared::llm_secrets::save_llm_secret(&config_path, environment, &secret)?;
            println!(
                "{}",
                serde_json::json!({"schema_version": 1, "updated": true})
            );
            return Ok(());
        }
        CliAction::ConfigDeleteSecret => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            let environment = cli
                .environment
                .as_deref()
                .context("config delete-secret requires --environment <name>")?;
            vault_management::ensure_environment_is_referenced(&config, environment)?;
            let removed = xiaoo_shared::llm_secrets::delete_llm_secret(&config_path, environment)?;
            println!(
                "{}",
                serde_json::json!({"schema_version": 1, "removed": removed})
            );
            return Ok(());
        }
        CliAction::ConfigCron => {
            let config_path = resolve_config_path(cli.config)?;
            let config = DaemonConfig::load_from(&config_path)?;
            println!(
                "{}",
                serde_json::to_string(&cron_management::cron_report(&config))?
            );
            return Ok(());
        }
        CliAction::ConfigRenderCron => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            let draft = serde_json::from_str::<cron_management::CronJobsDraft>(&input)
                .context("failed to parse Cron jobs draft JSON from stdin")?;
            println!(
                "{}",
                serde_json::to_string(&cron_management::render_cron_jobs(draft))?
            );
            return Ok(());
        }
        CliAction::ProtocolSchema => {
            println!("{}", xiaoo_shared::daemon_protocol::protocol_contract());
            return Ok(());
        }
        CliAction::Serve => {}
    }
    run_daemon(DaemonRunOptions {
        config_path: cli.config,
        mcp_config_path: cli.mcp_config,
        host: cli.host,
        port: cli.port,
        dashboard_cli_host: cli.dashboard_host,
        dashboard_cli_port: cli.dashboard_port,
        no_dashboard: cli.no_dashboard,
        ready_stdio: cli.ready_stdio,
        bearer_token_env: cli.bearer_token_env,
        log_file: cli.log_file,
    })
    .await
}

fn validate_config(config_path: Option<PathBuf>) -> Result<()> {
    let config_path = resolve_config_path(config_path)?;
    let report = config_validation::validate_config_file(&config_path);
    println!("{}", serde_json::to_string(&report)?);
    if report.valid {
        Ok(())
    } else {
        bail!("configuration validation failed")
    }
}

/// Address the MCP auto-initialize middleware should dial for its loopback
/// handshake: the listener's own resolved address, except that a wildcard
/// bind (`0.0.0.0` / `::`) is mapped to the matching loopback address so the
/// internal client always dials an address the listener actually answers on.
fn loopback_dial_addr(resolved: SocketAddr) -> SocketAddr {
    let ip = match resolved.ip() {
        std::net::IpAddr::V4(v4) if v4.is_unspecified() => {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        }
        std::net::IpAddr::V6(v6) if v6.is_unspecified() => {
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        }
        other => other,
    };
    SocketAddr::new(ip, resolved.port())
}

/// Daemon launch options, mirrored one-to-one from the CLI flags.
struct DaemonRunOptions {
    config_path: Option<PathBuf>,
    mcp_config_path: Option<PathBuf>,
    host: String,
    port: u16,
    dashboard_cli_host: Option<String>,
    dashboard_cli_port: Option<u16>,
    no_dashboard: bool,
    ready_stdio: bool,
    bearer_token_env: Option<String>,
    log_file: Option<PathBuf>,
}

async fn run_daemon(options: DaemonRunOptions) -> Result<()> {
    let DaemonRunOptions {
        config_path,
        mcp_config_path,
        host,
        port,
        dashboard_cli_host,
        dashboard_cli_port,
        no_dashboard,
        ready_stdio,
        bearer_token_env,
        log_file,
    } = options;
    let config_path = resolve_config_path(config_path)?;
    xiaoo_shared::llm_secrets::init_llm_secrets(&config_path)?;
    let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (config, config_content) = DaemonConfig::load_with_mcp_config_with_content(
        &config_path,
        mcp_config_path.as_deref(),
        &workspace,
        dirs::home_dir().as_deref(),
    )?;
    // Identity from the same read that produced the config: a re-read
    // could pick up an edit this daemon never merged.
    let config_identity = Some(
        xiaoo_shared::config_identity::ConfigFileIdentity::from_loaded_content(
            &config_path,
            config_content.as_bytes(),
        ),
    );
    let mcp_server_config = config.resolve_mcp_server_config()?;
    let hooker_config = config.app.hooker.clone();
    let bearer_auth = match bearer_token_env {
        Some(env_name) => {
            let token = std::env::var(&env_name).with_context(|| {
                format!("bearer token environment variable `{env_name}` is not set")
            })?;
            if token.trim().is_empty() {
                bail!("bearer token environment variable `{env_name}` is empty");
            }
            Some(HttpBearerAuthConfig::new(token))
        }
        None => config.http_bearer_token()?.map(HttpBearerAuthConfig::new),
    };
    // Fail closed: the runtime API exposes shell execution
    // (`/api/v1/runtimes/exec`) plus arbitrary file read/write. When no bearer
    // token is configured the auth middleware is not mounted at all
    // (`apply_http_bearer_auth` returns the router unchanged), so binding a
    // non-loopback address would publish an unauthenticated control plane.
    // Refuse to start instead of serving it silently.
    let listen_addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .with_context(|| format!("invalid listen address {host}:{port}"))?;
    ensure_external_bind_is_authenticated(listen_addr, bearer_auth.is_some())?;
    // Browser-facing hardening: CORS is limited to loopback origins (plus
    // any explicitly configured ones) and, on loopback binds, the Host
    // header must name this listener to close the DNS-rebinding hole.
    let security = HttpSecurityPolicy {
        listen_addr: Some(listen_addr),
        allowed_origins: config.app.http.allowed_origins.clone(),
    };
    let rate_limit = config.app.http.rate_limit.clone();
    let resolver = Arc::new(ConfiguredRuntimeResolver::from_config(&config).await?);
    let session_store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::default());
    let backend_manager = Arc::new(BackendManager::new());
    let memory_automation = match McpMemoryAutomation::connect(
        config.app.memory_automation.clone(),
        &config.app.mcp.servers,
    )
    .await
    {
        Ok(automation) => automation,
        Err(error) => {
            tracing::warn!(error = %error, "memory automation disabled after startup error");
            None
        }
    };
    let memory_automation_for_shutdown = memory_automation.clone();
    let serve_result = async {
        // Start the cross-process signal handler so backends owned by this
        // daemon that another process has marked for eviction get evicted
        // immediately upon receiving SIGUSR1.
        let handler_handle = backend_manager
            .clone()
            .start_signal_handler(session_store.clone());
        tokio::spawn(async move {
            handler_handle.await.ok();
        });
        let interaction_timeout_secs = config.interaction_timeout_secs();
        let app =
        AppBootstrap::from_session_components_with_hooks_and_backend_manager_and_memory_automation(
            session_store.clone(),
            resolver,
            hooker_config,
            backend_manager.clone(),
            memory_automation,
            Some(std::time::Duration::from_secs(interaction_timeout_secs)),
            // Daemon-only: remote TUIs refresh their attach leases over HTTP,
            // so the reaper's "no live lease = no holder" criteria hold here
            // (and only here — see ReaperPolicy).
            ReaperPolicy::Enabled,
        )?;
        let session_service = app.session_service.clone();
        let session_control_plane = app.session_control_plane.clone();
        let reaper_handle = app.reaper_handle;
        let feishu_config = config.feishu_config()?;
        let telegram_config = config.telegram_config()?;
        let channel_manager = Arc::new(ChannelManager::new(
            feishu_config.clone(),
            telegram_config.clone(),
        ));

        if let Some(telegram_config) = telegram_config.clone().filter(|config| {
            config.event_transport == crate::channels::TelegramEventTransport::Polling
        }) {
            spawn_telegram_polling_service(
                telegram_config,
                session_service.clone(),
                interaction_timeout_secs,
                channel_manager.clone(),
            )
            .context("failed to start telegram polling service")?;
        }

        if let Some(feishu_config) = feishu_config {
            if feishu_config.event_transport == FeishuEventTransport::Websocket {
                spawn_feishu_websocket_service(
                    feishu_config,
                    session_service.clone(),
                    interaction_timeout_secs,
                    channel_manager.clone(),
                )
                .context("failed to start Feishu websocket service")?;
            }
        }

        // ── Cron scheduler ──────────────────────────────────────────
        let cron_enabled = config.cron_section().is_some();
        let cron_scheduler = match config.resolve_cron_jobs() {
            Ok(jobs) if !jobs.is_empty() => {
                let global = config
                    .cron_section()
                    .expect("cron section must exist when jobs loaded");
                let total = jobs.len();
                let enabled_count = jobs.iter().filter(|j| j.enabled).count();
                if enabled_count > 0 {
                    Some(Arc::new(CronScheduler::new(
                        jobs,
                        global.max_concurrent_jobs,
                        session_service.clone(),
                        session_control_plane.clone(),
                    )))
                } else {
                    tracing::info!(total, "no enabled cron jobs");
                    None
                }
            }
            Ok(_) => {
                if cron_enabled {
                    tracing::info!("cron section present but no jobs configured");
                }
                None
            }
            Err(error) => {
                tracing::error!(%error, "failed to load cron jobs, cron disabled");
                None
            }
        };

        let channel_runtimes = config.channel_runtimes()?;
        let security_listen_addr = security.listen_addr;
        // Bind before building the router: the MCP auto-initialize
        // middleware needs the *resolved* address (the kernel picks the port
        // for `--port 0`, and a specific non-loopback bind only answers on
        // that IP), so it must exist before `create_mcp_router`.
        let listener = tokio::net::TcpListener::bind(listen_addr)
            .await
            .with_context(|| format!("failed to bind {listen_addr}"))?;
        let resolved_addr = listener
            .local_addr()
            .context("failed to resolve daemon listener address")?;
        let mut router = if channel_runtimes.is_empty() {
            create_router_with_control_plane_and_auth(
                session_service.clone(),
                session_control_plane.clone(),
                bearer_auth,
                rate_limit.clone(),
                cron_scheduler.clone(),
                channel_manager.clone(),
                security.clone(),
                config_identity.clone(),
            )
        } else {
            create_router_with_channel_runtimes_control_plane_and_timeout_and_auth(
                session_service.clone(),
                session_control_plane.clone(),
                ChannelRouterOptions {
                    runtimes: channel_runtimes,
                    interaction_timeout_secs,
                    bearer_auth,
                    rate_limit: rate_limit.clone(),
                    cron_scheduler: cron_scheduler.clone(),
                    channel_manager: channel_manager.clone(),
                    security,
                    config_identity,
                },
            )
            .map_err(anyhow::Error::new)
            .context("failed to create router with channel runtimes")?
        };
        if let Some(mcp_server_config) = mcp_server_config {
            // The MCP router joins the API listener after `create_router_*`
            // applied the security layers, and axum layers only wrap routes
            // that already exist — so wrap it with the same Host guard here
            // instead of relying on the merge to inherit it.
            let local_base_url = format!("http://{}", loopback_dial_addr(resolved_addr));
            let mcp_router = apply_loopback_host_guard(
                create_mcp_router(
                    mcp_server_config,
                    session_service.clone(),
                    session_control_plane.clone(),
                    session_store.clone(),
                    rate_limit.clone(),
                    local_base_url,
                    log_file.is_some(),
                ),
                security_listen_addr,
            );
            router = router.merge(mcp_router);
        }

        // Dashboard runs on its own listener so it never shares the runtime
        // API port (and its bearer auth). When `[http.dashboard].enabled = false`
        // is set in the config, `dashboard_port` resolves to `None` and no
        // dashboard server is started.
        if no_dashboard {
            tracing::info!("dashboard disabled by --no-dashboard");
        } else if let Some(dash_addr) = spawn_dashboard_server(
            &config,
            dashboard_cli_host,
            dashboard_cli_port,
            session_store.clone(),
            backend_manager.clone(),
        )
        .await?
        {
            tracing::info!(%dash_addr, "dashboard ready at http://{dash_addr}");
            eprintln!("dashboard ready at http://{dash_addr}");
        } else {
            tracing::info!("dashboard disabled by config ([http.dashboard].enabled = false)");
        }

        tracing::info!(config = %config_path.display(), %resolved_addr, "starting xiaoo daemon");
        if ready_stdio {
            let ready = xiaoo_shared::daemon_protocol::response::DaemonReadyMessage {
                r#type: xiaoo_shared::daemon_protocol::response::DaemonReadyMessageType::Ready,
                service: xiaoo_shared::daemon_protocol::response::DaemonService::XiaooDaemon,
                host: resolved_addr.ip().to_string(),
                port: resolved_addr.port(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                protocol_version: xiaoo_shared::daemon_protocol::PROTOCOL_VERSION,
            };
            println!("{}", serde_json::to_string(&ready)?);
            std::io::stdout()
                .flush()
                .context("failed to flush daemon ready message")?;
        }
        let serve_result = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("axum server exited unexpectedly");

        // Stop the reaper before tearing down backends so a sweep that raced
        // the shutdown signal cannot force-close sessions mid-teardown.
        // `abort()` only schedules cancellation for the reaper's next await
        // point, so the handle must also be awaited: once it resolves the
        // task has fully terminated and no in-flight sweep can interleave
        // with the backend teardown below.
        if let Some(reaper) = reaper_handle {
            reaper.abort();
            let _ = reaper.await;
        }

        // Gracefully shutdown cron scheduler
        if let Some(scheduler) = cron_scheduler {
            scheduler.stop().await;
        }

        // Best-effort sandbox cleanup with a bounded timeout so a slow/stuck
        // provider delete call cannot keep the daemon alive indefinitely after a
        // shutdown signal. Matches the TUI exit path which also bounds remote
        // close to a few seconds.
        let shutdown_result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            backend_manager.shutdown_all(),
        )
        .await;
        match shutdown_result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "failed to shutdown daemon backend manager");
            }
            Err(_) => {
                tracing::warn!(
                    "daemon backend manager shutdown timed out after 10s; \
                 some sandboxes may linger and will be reclaimed lazily"
                );
            }
        }
        serve_result
    }
    .await;
    if let Some(automation) = memory_automation_for_shutdown {
        match tokio::time::timeout(std::time::Duration::from_secs(5), automation.close()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "failed to close daemon MCP memory automation");
            }
            Err(_) => {
                tracing::warn!("daemon MCP memory automation close timed out after 5 seconds");
            }
        }
    }
    serve_result
}

/// Bind the dashboard listener. Starts at the preferred port (default
/// `28081`) and, if that port is already in use, walks forward up to 100
/// ports before giving up so a port conflict never blocks daemon startup.
/// Returns the resolved `SocketAddr` that was actually bound (which may
/// differ from the requested port), or `None` when the dashboard was
/// disabled via config.
async fn spawn_dashboard_server(
    config: &DaemonConfig,
    cli_host: Option<String>,
    cli_port: Option<u16>,
    session_store: Arc<dyn SessionStore>,
    backend_manager: Arc<BackendManager>,
) -> Result<Option<SocketAddr>> {
    let Some(requested_port) = config.dashboard_port(cli_port) else {
        return Ok(None);
    };
    let host = config.dashboard_host(cli_host);

    let max_attempts: u16 = defaults::DEFAULT_DASHBOARD_PORT_CONFLICT_ATTEMPTS;
    let mut current_port = requested_port;
    let listener = loop {
        let Ok(addr) = format!("{host}:{current_port}").parse::<SocketAddr>() else {
            bail!("invalid dashboard listen address {host}:{current_port}");
        };
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => break listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                let attempt = current_port.wrapping_sub(requested_port) + 1;
                if attempt >= max_attempts {
                    bail!(
                        "dashboard port {requested_port} and the next {} ports are all in use; \
                         set [http.dashboard].port or pass --dashboard-port to pick a free one",
                        max_attempts - 1
                    );
                }
                tracing::warn!(
                    "dashboard port {current_port} in use, trying {}",
                    current_port.wrapping_add(1)
                );
                current_port = current_port.wrapping_add(1);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("failed to bind dashboard {addr}"));
            }
        }
    };

    let bound_addr = listener
        .local_addr()
        .with_context(|| "failed to read bound dashboard address")?;
    // The dashboard is read-only but still exposes session/sandbox metadata,
    // so its listener gets the same Host-header guard as the API listener to
    // close the DNS-rebinding hole CORS cannot block. Non-loopback dashboard
    // binds are fronted by explicit configuration and skip the guard.
    let router = apply_loopback_host_guard(
        dashboard_router(DashboardState::new(session_store, backend_manager)),
        Some(bound_addr),
    );
    tokio::spawn(async move {
        let result = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = wait_for_shutdown_signal().await;
            })
            .await;
        if let Err(error) = result {
            tracing::warn!(error = %error, "dashboard server exited with error");
        }
    });
    Ok(Some(bound_addr))
}

/// Future that completes when the daemon receives a shutdown signal (SIGINT or
/// SIGTERM). Wired into [`axum::serve`] via `with_graceful_shutdown` so that
/// the HTTP server stops accepting new connections and the `shutdown_all`
/// cleanup path that follows actually runs — without this the OS default
/// action terminates the process immediately and owned sandboxes are never
/// deleted. Also emits the single "received <signal>" log line; secondary
/// listeners (dashboard) should use [`wait_for_shutdown_signal`] instead so a
/// single Ctrl+C does not produce duplicate log lines.
async fn shutdown_signal() {
    match wait_for_shutdown_signal().await {
        "SIGINT" => {
            tracing::info!("received SIGINT (Ctrl+C), initiating graceful shutdown")
        }
        "SIGTERM" => tracing::info!("received SIGTERM, initiating graceful shutdown"),
        _ => {}
    }
}

/// Same as [`shutdown_signal`] but silent — no "received <signal>" log line.
/// Used by secondary `axum::serve` listeners (e.g. the dashboard server) so
/// that only the primary daemon handler logs the signal; each call still
/// installs its own SIGINT/SIGTERM listener, which is supported by tokio.
/// Returns the signal kind as a `&'static str` (`"SIGINT"` / `"SIGTERM"`,
/// or `""` on the non-Unix error path where nothing useful was received).
async fn wait_for_shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        // `None` when the handler could not be installed; the SIGTERM branch
        // below stays pending forever in that case so SIGINT alone still
        // drives the shutdown.
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => Some(s),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "failed to install SIGTERM handler; only SIGINT will trigger shutdown"
                );
                None
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT",
            _ = async {
                match &mut sigterm {
                    Some(s) => s.recv().await,
                    None => std::future::pending().await,
                }
            } => "SIGTERM",
        }
    }
    #[cfg(not(unix))]
    {
        match tokio::signal::ctrl_c().await {
            Ok(()) => "SIGINT",
            Err(error) => {
                tracing::warn!(error = %error, "failed to listen for Ctrl+C");
                ""
            }
        }
    }
}

fn spawn_feishu_websocket_service(
    feishu_config: FeishuConfig,
    session_service: Arc<dyn xiaoo_shared::gateway::SessionService>,
    interaction_timeout_secs: u64,
    channel_manager: Arc<ChannelManager>,
) -> Result<()> {
    let runtime = build_feishu_runtime(feishu_config.clone()).map_err(anyhow::Error::new)?;
    let processor = ChannelRuntimeProcessor::with_monitor(
        session_service,
        interaction_timeout_secs,
        channel_manager,
    );
    let service = FeishuWebsocketService::new(feishu_config).map_err(anyhow::Error::new)?;
    let handler: FeishuWebsocketMessageHandler = Arc::new(move |message| {
        let processor = processor.clone();
        let runtime = runtime.clone();
        Box::pin(async move {
            if let Err(error) = processor.process_message(runtime, message).await {
                tracing::warn!("failed to process Feishu websocket message: {error}");
            }
        }) as BoxFuture<'static, ()>
    });
    tracing::info!("starting Feishu websocket transport");
    tokio::spawn(async move {
        service.run_forever(handler).await;
    });
    Ok(())
}

fn spawn_telegram_polling_service(
    telegram_config: TelegramConfig,
    session_service: Arc<dyn xiaoo_shared::gateway::SessionService>,
    interaction_timeout_secs: u64,
    channel_manager: Arc<ChannelManager>,
) -> Result<()> {
    let runtime = build_telegram_runtime(telegram_config.clone()).map_err(anyhow::Error::new)?;
    let processor = ChannelRuntimeProcessor::with_monitor(
        session_service,
        interaction_timeout_secs,
        channel_manager,
    );
    let service = TelegramPollingService::new(telegram_config).map_err(anyhow::Error::new)?;
    let handler: TelegramPollingMessageHandler = Arc::new(move |message| {
        let processor = processor.clone();
        let runtime = runtime.clone();
        Box::pin(async move {
            if let Err(error) = processor.process_message(runtime, message).await {
                tracing::warn!("failed to process telegram polling message: {error}");
            }
        }) as BoxFuture<'static, ()>
    });
    tracing::info!("starting telegram polling transport");
    tokio::spawn(async move {
        service.run_forever(handler).await;
    });
    Ok(())
}

// 初始化全局 tracing 订阅器。启用 `--log-file` 时返回 non-blocking writer
// 的 guard：调用方必须以局部变量持有到进程退出，guard 被 drop 时后台线程
// 才会把剩余缓冲刷盘（static 变量在进程退出时不会执行 Drop，会把尾部日志
// 丢掉）。
fn init_tracing(
    log_file: Option<PathBuf>,
) -> Result<Option<tracing_appender::non_blocking::WorkerGuard>> {
    use tracing_subscriber::fmt::layer;
    use tracing_subscriber::prelude::*;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,xiaoo_serverside=debug,xiaoo_shared=debug"));
    let stderr_layer = layer().with_target(false).with_filter(filter.clone());
    let subscriber = tracing_subscriber::registry().with(stderr_layer);
    let Some(path) = log_file else {
        let _ = subscriber.try_init();
        return Ok(None);
    };
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create log directory {}", parent.display()))?;
        }
    }
    // Fail fast：`tracing_appender` 内部对写入错误是静默的，这里先探测一次
    // 可写性，避免进程按“已开启落盘 + 逐请求 access log”的代价运行却一条
    // 日志都写不出来。
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("failed to open log file {}", path.display()))?;
    let file_appender = tracing_appender::rolling::never("", &path);
    let (writer, guard) = tracing_appender::non_blocking(file_appender);
    let file_layer = layer()
        .with_target(false)
        .with_writer(writer)
        .with_filter(filter);
    let _ = subscriber.with(file_layer).try_init();
    Ok(Some(guard))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliAction {
    Serve,
    ValidateConfig,
    ConfigSchema,
    ConfigProviders,
    ConfigInspect,
    ConfigTestModel,
    ConfigModels,
    ConfigRoles,
    ConfigAgents,
    ConfigTestAgent,
    ConfigTools,
    ConfigCustomTools,
    ConfigRenderCustomTool,
    ConfigTestCustomTool,
    ConfigSkills,
    ConfigHooks,
    ConfigTestHook,
    ConfigMcp,
    ConfigMcpServer,
    ConfigLsp,
    ConfigInstallLsp,
    ConfigTestLsp,
    ConfigMemory,
    ConfigMemoryQueue,
    ConfigCompact,
    ConfigBackend,
    ConfigChannels,
    ConfigHttp,
    ConfigTrace,
    ConfigVault,
    ConfigSetSecret,
    ConfigDeleteSecret,
    ConfigCron,
    ConfigRenderCron,
    ProtocolSchema,
}

#[derive(Debug)]
struct Cli {
    action: CliAction,
    config: Option<PathBuf>,
    mcp_config: Option<PathBuf>,
    host: String,
    port: u16,
    dashboard_host: Option<String>,
    dashboard_port: Option<u16>,
    no_dashboard: bool,
    ready_stdio: bool,
    bearer_token_env: Option<String>,
    profile: Option<String>,
    agent: Option<String>,
    hooker: Option<String>,
    server: Option<String>,
    workspace: Option<PathBuf>,
    manifest: Option<PathBuf>,
    allow_effects: bool,
    memory_queue_action: Option<memory_management::MemoryQueueAction>,
    environment: Option<String>,
    log_file: Option<PathBuf>,
    help: bool,
}

impl Cli {
    fn parse<I>(args: I) -> Result<Self>
    where
        I: IntoIterator<Item = String>,
    {
        let mut config = None;
        let mut mcp_config = None;
        let mut host = defaults::DEFAULT_DAEMON_HOST.to_string();
        let mut port = defaults::DEFAULT_DAEMON_PORT;
        let mut dashboard_host: Option<String> = None;
        let mut dashboard_port: Option<u16> = None;
        let mut no_dashboard = false;
        let mut ready_stdio = false;
        let mut bearer_token_env = None;
        let mut profile = None;
        let mut agent = None;
        let mut hooker = None;
        let mut server = None;
        let mut workspace = None;
        let mut manifest = None;
        let mut allow_effects = false;
        let mut memory_queue_action = None;
        let mut environment = None;
        let mut log_file: Option<PathBuf> = None;
        let mut remaining = args.into_iter().collect::<Vec<_>>();
        let action = match remaining.first().map(String::as_str) {
            Some("config") => {
                let action = match remaining.get(1).map(String::as_str) {
                    Some("validate") => CliAction::ValidateConfig,
                    Some("schema") => CliAction::ConfigSchema,
                    Some("providers") => CliAction::ConfigProviders,
                    Some("inspect") => CliAction::ConfigInspect,
                    Some("test-model") => CliAction::ConfigTestModel,
                    Some("models") => CliAction::ConfigModels,
                    Some("roles") => CliAction::ConfigRoles,
                    Some("agents") => CliAction::ConfigAgents,
                    Some("test-agent") => CliAction::ConfigTestAgent,
                    Some("tools") => CliAction::ConfigTools,
                    Some("custom-tools") => CliAction::ConfigCustomTools,
                    Some("render-custom-tool") => CliAction::ConfigRenderCustomTool,
                    Some("test-custom-tool") => CliAction::ConfigTestCustomTool,
                    Some("skills") => CliAction::ConfigSkills,
                    Some("hooks") => CliAction::ConfigHooks,
                    Some("test-hook") => CliAction::ConfigTestHook,
                    Some("mcp") => CliAction::ConfigMcp,
                    Some("mcp-server") => CliAction::ConfigMcpServer,
                    Some("lsp") => CliAction::ConfigLsp,
                    Some("install-lsp") => CliAction::ConfigInstallLsp,
                    Some("test-lsp") => CliAction::ConfigTestLsp,
                    Some("memory") => CliAction::ConfigMemory,
                    Some("memory-queue") => {
                        let value = remaining
                            .get(2)
                            .context("config memory-queue requires `status`, `retry-failed`, or `clear-failed`")?;
                        memory_queue_action = Some(match value.as_str() {
                            "status" => memory_management::MemoryQueueAction::Status,
                            "retry-failed" => memory_management::MemoryQueueAction::RetryFailed,
                            "clear-failed" => memory_management::MemoryQueueAction::ClearFailed,
                            _ => bail!("unknown memory queue action `{value}`; expected `status`, `retry-failed`, or `clear-failed`"),
                        });
                        remaining.remove(2);
                        CliAction::ConfigMemoryQueue
                    }
                    Some("compact") => CliAction::ConfigCompact,
                    Some("backend") => CliAction::ConfigBackend,
                    Some("channels") => CliAction::ConfigChannels,
                    Some("http") => CliAction::ConfigHttp,
                    Some("trace") => CliAction::ConfigTrace,
                    Some("vault") => CliAction::ConfigVault,
                    Some("set-secret") => CliAction::ConfigSetSecret,
                    Some("delete-secret") => CliAction::ConfigDeleteSecret,
                    Some("cron") => CliAction::ConfigCron,
                    Some("render-cron") => CliAction::ConfigRenderCron,
                    _ => bail!("unknown config command; run `xiaoo-daemon --help` for the current command list"),
                };
                remaining.drain(0..2);
                action
            }
            Some("protocol") if remaining.get(1).map(String::as_str) == Some("schema") => {
                remaining.drain(0..2);
                CliAction::ProtocolSchema
            }
            _ => CliAction::Serve,
        };
        let mut index = 0;
        while index < remaining.len() {
            match remaining[index].as_str() {
                "--help" | "-h" => {
                    return Ok(Self {
                        action,
                        config,
                        mcp_config,
                        host,
                        port,
                        dashboard_host,
                        dashboard_port,
                        no_dashboard,
                        ready_stdio,
                        bearer_token_env,
                        profile,
                        agent,
                        hooker,
                        server,
                        workspace,
                        manifest,
                        allow_effects,
                        memory_queue_action,
                        environment,
                        log_file,
                        help: true,
                    });
                }
                "--config" => {
                    index += 1;
                    let value = remaining.get(index).context("missing value for --config")?;
                    config = Some(PathBuf::from(value));
                }
                "--mcp-config" => {
                    index += 1;
                    let value = remaining
                        .get(index)
                        .context("missing value for --mcp-config")?;
                    mcp_config = Some(PathBuf::from(value));
                }
                "--host" => {
                    index += 1;
                    let value = remaining.get(index).context("missing value for --host")?;
                    host = value.clone();
                }
                "--port" => {
                    index += 1;
                    let value = remaining.get(index).context("missing value for --port")?;
                    port = value
                        .parse()
                        .with_context(|| format!("invalid port `{value}`"))?;
                }
                "--dashboard-host" => {
                    index += 1;
                    let value = remaining
                        .get(index)
                        .context("missing value for --dashboard-host")?;
                    dashboard_host = Some(value.clone());
                }
                "--dashboard-port" => {
                    index += 1;
                    let value = remaining
                        .get(index)
                        .context("missing value for --dashboard-port")?;
                    dashboard_port = Some(
                        value
                            .parse()
                            .with_context(|| format!("invalid dashboard port `{value}`"))?,
                    );
                }
                "--no-dashboard" => {
                    no_dashboard = true;
                }
                "--ready-stdio" => {
                    ready_stdio = true;
                }
                "--bearer-token-env" => {
                    index += 1;
                    let value = remaining
                        .get(index)
                        .context("missing value for --bearer-token-env")?;
                    if value.trim().is_empty() {
                        bail!("--bearer-token-env must not be empty");
                    }
                    bearer_token_env = Some(value.clone());
                }
                "--profile" => {
                    index += 1;
                    let value = remaining
                        .get(index)
                        .context("missing value for --profile")?;
                    if value.trim().is_empty() {
                        bail!("--profile must not be empty");
                    }
                    profile = Some(value.clone());
                }
                "--agent" => {
                    index += 1;
                    let value = remaining.get(index).context("missing value for --agent")?;
                    if value.trim().is_empty() {
                        bail!("--agent must not be empty");
                    }
                    agent = Some(value.clone());
                }
                "--hooker" => {
                    index += 1;
                    let value = remaining.get(index).context("missing value for --hooker")?;
                    if value.trim().is_empty() {
                        bail!("--hooker must not be empty");
                    }
                    hooker = Some(value.clone());
                }
                "--server" => {
                    index += 1;
                    let value = remaining.get(index).context("missing value for --server")?;
                    if value.trim().is_empty() {
                        bail!("--server must not be empty");
                    }
                    server = Some(value.clone());
                }
                "--workspace" => {
                    index += 1;
                    let value = remaining
                        .get(index)
                        .context("missing value for --workspace")?;
                    workspace = Some(PathBuf::from(value));
                }
                "--manifest" => {
                    index += 1;
                    let value = remaining
                        .get(index)
                        .context("missing value for --manifest")?;
                    manifest = Some(PathBuf::from(value));
                }
                "--allow-effects" => {
                    allow_effects = true;
                }
                "--environment" => {
                    index += 1;
                    let value = remaining
                        .get(index)
                        .context("missing value for --environment")?;
                    environment = Some(value.clone());
                }
                "--log-file" => {
                    index += 1;
                    let value = remaining
                        .get(index)
                        .context("missing value for --log-file")?;
                    log_file = Some(PathBuf::from(value));
                }
                other => bail!("unknown argument `{other}`"),
            }
            index += 1;
        }
        Ok(Self {
            action,
            config,
            mcp_config,
            host,
            port,
            dashboard_host,
            dashboard_port,
            no_dashboard,
            ready_stdio,
            bearer_token_env,
            profile,
            agent,
            hooker,
            server,
            workspace,
            manifest,
            allow_effects,
            memory_queue_action,
            environment,
            log_file,
            help: false,
        })
    }
}

fn print_usage() {
    eprintln!(
        "Usage: xiaoo-daemon [--config <path>] [--mcp-config <path>] [--host <host>] [--port <port>]\n\
         \x20                  [--dashboard-host <host>] [--dashboard-port <port>]\n\
         \x20                  [--no-dashboard] [--ready-stdio] [--bearer-token-env <name>] [--log-file <path>]\n\n\
         \x20     xiaoo-daemon config validate [--config <path>]\n\n\
         \x20     xiaoo-daemon config schema\n\n\
         \x20     xiaoo-daemon config providers\n\n\
         \x20     xiaoo-daemon config inspect [--config <path>] [daemon overrides]\n\n\
         \x20     xiaoo-daemon config test-model --profile <id> [--config <path>]\n\n\
         \x20     xiaoo-daemon config models --profile <id> [--config <path>]\n\n\
         \x20     xiaoo-daemon config roles [--config <path>]\n\n\
         \x20     xiaoo-daemon config agents [--config <path>]\n\n\
         \x20     xiaoo-daemon config test-agent --agent <id> [--config <path>]\n\n\
         \x20     xiaoo-daemon config tools [--config <path>] [--mcp-config <path>]\n\n\
         \x20     xiaoo-daemon config custom-tools [--config <path>]\n\n\
         \x20     xiaoo-daemon config render-custom-tool < draft.json\n\n\
         \x20     xiaoo-daemon config test-custom-tool --manifest <path> [--allow-effects] [--config <path>] < input.json\n\n\
         \x20     xiaoo-daemon config skills [--config <path>]\n\n\
         \x20     xiaoo-daemon config hooks [--config <path>]\n\n\
         \x20     xiaoo-daemon config test-hook --hooker <id> [--config <path>]\n\n\
         \x20     xiaoo-daemon config mcp [--config <path>] [--mcp-config <path>]\n\n\
         \x20     xiaoo-daemon config mcp-server [--config <path>]\n\n\
         \x20     xiaoo-daemon config lsp [--config <path>]\n\n\
         \x20     xiaoo-daemon config install-lsp --server <id> [--config <path>]\n\n\
         \x20     xiaoo-daemon config test-lsp --server <id> [--workspace <path>] [--config <path>]\n\n\
         \x20     xiaoo-daemon config memory [--config <path>] [--mcp-config <path>]\n\n\
         \x20     xiaoo-daemon config memory-queue <status|retry-failed|clear-failed> [--config <path>]\n\n\
         \x20     xiaoo-daemon config compact [--config <path>]\n\n\
         \x20     xiaoo-daemon config backend [--config <path>]\n\n\
         \x20     xiaoo-daemon config channels [--config <path>]\n\n\
         \x20     xiaoo-daemon config http [--config <path>] [--host <host>] [--port <port>] [--no-dashboard]\n\n\
         \x20     xiaoo-daemon config trace [--config <path>]\n\n\
         \x20     xiaoo-daemon config vault [--config <path>]\n\n\
         \x20     xiaoo-daemon config set-secret --environment <name> [--config <path>] < secret\n\n\
         \x20     xiaoo-daemon config delete-secret --environment <name> [--config <path>]\n\n\
         \x20     xiaoo-daemon config cron [--config <path>]\n\n\
         \x20     xiaoo-daemon config render-cron < draft.json\n\n\
         \x20     xiaoo-daemon protocol schema\n\n\
         Defaults: --host {} --port {}\n\
         \x20         --dashboard-host {} --dashboard-port {}\n\n\
         Dashboard port auto-increments on conflict ({}, {}, ...).\n\
         --log-file enables file logging and MCP request/response access logging.",
        defaults::DEFAULT_DAEMON_HOST,
        defaults::DEFAULT_DAEMON_PORT,
        defaults::DEFAULT_DASHBOARD_HOST,
        defaults::DEFAULT_DASHBOARD_PORT,
        defaults::DEFAULT_DASHBOARD_PORT,
        defaults::DEFAULT_DASHBOARD_PORT.wrapping_add(1),
    );
}

/// Refuse to serve the exec-capable runtime API on a non-loopback address
/// without bearer authentication.
///
/// The protected route group contains `/api/v1/runtimes/exec`,
/// `/api/v1/runtimes/read-file` and `/api/v1/runtimes/write-file`. With no
/// bearer token configured, `apply_http_bearer_auth` mounts no middleware at
/// all, and anonymous callers also bypass the attach-lease check, so an
/// externally reachable listener is an unauthenticated remote code execution
/// surface. Fail closed instead of starting it.
fn ensure_external_bind_is_authenticated(
    listen_addr: SocketAddr,
    authenticated: bool,
) -> Result<()> {
    if listen_addr.ip().is_loopback() || authenticated {
        return Ok(());
    }
    bail!(
        "refusing to start: the runtime API (including /api/v1/runtimes/exec, \
         /api/v1/runtimes/read-file and /api/v1/runtimes/write-file) would be \
         reachable without authentication on {listen_addr}. Configure \
         [http].bearer_token or [http].bearer_token_env (or pass \
         --bearer-token-env <NAME>), or bind a loopback address such as \
         --host {}.",
        defaults::DEFAULT_DAEMON_HOST
    );
}

#[cfg(test)]
#[path = "../../../tests/unit/serverside/main_test.rs"]
mod tests;
