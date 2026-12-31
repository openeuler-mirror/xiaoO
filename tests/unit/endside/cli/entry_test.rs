use super::*;

#[test]
fn serve_and_export_use_the_shared_daemon_defaults() {
    let defaults = xiaoo_shared::config::defaults::DEFAULT_DAEMON_HOST;
    let serve = Args::try_parse_from(["xiaoo", "serve"]).unwrap();
    assert!(matches!(
        serve.command,
        Some(Command::Serve { port, hostname })
            if port == xiaoo_shared::config::defaults::DEFAULT_DAEMON_PORT
                && hostname == defaults
    ));

    let export = Args::try_parse_from(["xiaoo", "export", "session-id"]).unwrap();
    assert!(matches!(
        export.command,
        Some(Command::Export { port, .. })
            if port == xiaoo_shared::config::defaults::DEFAULT_DAEMON_PORT
    ));
}

#[test]
fn parses_explicit_mcp_config_path() {
    let args = Args::try_parse_from([
        "xiaoo",
        "--mcp-config",
        "/tmp/mcp.json",
        "run",
        "--prompt",
        "hello",
    ])
    .expect("CLI should accept --mcp-config");

    assert_eq!(
        args.mcp_config.as_deref(),
        Some(std::path::Path::new("/tmp/mcp.json"))
    );
}

#[test]
fn serve_and_export_default_to_the_daemon_port() {
    let serve = Args::try_parse_from(["xiaoo", "serve"]).unwrap();
    assert!(matches!(
        serve.command,
        Some(Command::Serve { port, .. }) if port == xiaoo_shared::config::defaults::DEFAULT_DAEMON_PORT
    ));

    let export = Args::try_parse_from(["xiaoo", "export", "session-1"]).unwrap();
    assert!(matches!(
        export.command,
        Some(Command::Export { port, .. }) if port == xiaoo_shared::config::defaults::DEFAULT_DAEMON_PORT
    ));
}

#[test]
fn serve_forwards_resolved_config_and_mcp_path() {
    let config = ResolvedConfigPath {
        path: PathBuf::from("/tmp/custom-config.toml"),
        source: xiaoo_shared::config::ConfigPathSource::Explicit,
    };
    let command = daemon_serve_command(
        18_080,
        "127.0.0.1",
        Some(&config),
        Some(Path::new("/tmp/custom-mcp.json")),
    );
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    assert_eq!(
        args,
        [
            "--port",
            "18080",
            "--host",
            "127.0.0.1",
            "--config",
            "/tmp/custom-config.toml",
            "--mcp-config",
            "/tmp/custom-mcp.json",
        ]
    );
}

/// Decision table for `generate_title_from_prompt`: long prompts truncate
/// at ten words, short ones pass verbatim, blank ones yield no title.
#[test]
fn generate_title_truncates_long_prompts_and_rejects_blank_ones() {
    for (prompt, expected) in [
        (
            "Fix the bug in authentication module related to JWT token validation",
            Some("Fix the bug in authentication module related to JWT token"),
        ),
        ("Hello world", Some("Hello world")),
        ("", None),
        ("   ", None),
    ] {
        assert_eq!(
            generate_title_from_prompt(prompt),
            expected.map(str::to_string),
            "prompt: {prompt:?}"
        );
    }
}

#[test]
fn task_timeout_defaults_to_twelve_hours_and_accepts_override() {
    for (extra, expected) in [(vec![], 43_200), (vec!["--timeout", "120"], 120)] {
        let mut arguments = vec!["xiaoo", "run", "--prompt", "hello"];
        arguments.extend(extra);
        let args = Args::try_parse_from(arguments).unwrap();
        assert!(
            matches!(args.command, Some(Command::Run { timeout_secs, .. }) if timeout_secs == expected)
        );
    }
    assert!(Args::try_parse_from(["xiaoo", "run", "--prompt", "hello", "--timeout", "0"]).is_err());
}

#[test]
fn max_turns_is_optional_and_accepts_unlimited() {
    for (extra, expected) in [
        (vec![], None),
        (vec!["--max-turns", "0"], Some(0)),
        (vec!["--max-turns", "5"], Some(5)),
    ] {
        let mut arguments = vec!["xiaoo", "run", "--prompt", "hello"];
        arguments.extend(extra);
        let args = Args::try_parse_from(arguments).unwrap();
        assert!(
            matches!(args.command, Some(Command::Run { max_turns, .. }) if max_turns == expected)
        );
    }
}

#[test]
fn stop_reason_maps_every_soft_termination_and_skips_complete() {
    for (outcome, expected) in [
        (TurnOutcome::Complete, None),
        (TurnOutcome::MaxTurnsReached, Some("max_turns")),
        (TurnOutcome::BudgetExhausted, Some("max_tokens")),
        (TurnOutcome::Cancelled, Some("cancelled")),
    ] {
        assert_eq!(stop_reason(&outcome), expected, "{outcome:?}");
    }
}

#[test]
fn run_parses_positive_token_limits() {
    let defaults = Args::try_parse_from(["xiaoo", "run", "--prompt", "hello"]).unwrap();
    assert!(matches!(
        defaults.command,
        Some(Command::Run {
            context_window: None,
            max_tokens: None,
            ..
        })
    ));
    for (context_flag, output_flag) in [
        ("--context-window", "--max-tokens"),
        ("--context-limit-tokens", "--max-output-tokens"),
    ] {
        let explicit = Args::try_parse_from([
            "xiaoo",
            "run",
            "--prompt",
            "hello",
            context_flag,
            "32768",
            output_flag,
            "4096",
        ])
        .unwrap();
        assert!(matches!(
            explicit.command,
            Some(Command::Run {
                context_window: Some(32768),
                max_tokens: Some(4096),
                ..
            })
        ));
    }

    let help = Args::try_parse_from(["xiaoo", "run", "--help"])
        .err()
        .unwrap()
        .to_string();
    assert!(help.contains("--context-window"));
    assert!(help.contains("--max-tokens"));
    assert!(!help.contains("--context-limit-tokens"));
    assert!(!help.contains("--max-output-tokens"));

    for flag in ["--context-window", "--max-tokens"] {
        for value in ["0", "-1", "1.5", "4294967296"] {
            assert!(
                Args::try_parse_from(["xiaoo", "run", "--prompt", "hello", flag, value]).is_err()
            );
        }
        assert!(Args::try_parse_from([
            "xiaoo",
            "run",
            "--prompt",
            "hello",
            flag,
            "16",
            "--attach",
            "http://localhost",
        ])
        .is_err());
    }
}
