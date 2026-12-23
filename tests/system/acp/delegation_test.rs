use super::*;
use std::{collections::BTreeSet, fs, path::PathBuf};
use tokio::task::JoinHandle;

const ALL_TOOLS: &[&str] = &[
    "bash",
    "file_edit",
    "file_read",
    "file_write",
    "glob",
    "grep",
    "todo_write",
];
const IN_MEMORY_TOOLS: &[&str] = &["todo_write"];

async fn scripted_model(
    expected_tools: &'static [&str],
    steps: Vec<(&'static str, Value, Option<&'static str>)>,
    final_text: bool,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let task = tokio::spawn(async move {
        for (index, (name, args, prior_result)) in steps.into_iter().enumerate() {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let names: BTreeSet<_> = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, expected_tools.iter().copied().collect(), "{request}");
            if let Some(expected) = prior_result {
                let messages = request["messages"].as_array().unwrap();
                let tool = messages.iter().rev().find(|m| m["role"] == "tool").unwrap();
                assert!(tool.to_string().contains(expected), "{tool}");
                if expected == "preview-start" {
                    let json = tool["content"].as_str().unwrap();
                    assert!(json.len() <= 32 * 1024);
                    let read: Value = serde_json::from_str(json).unwrap();
                    assert_eq!(read["type"], "text");
                    assert_eq!(read["numLines"], 1);
                    let body = read["content"].as_str().unwrap();
                    assert!(body.starts_with("preview-start \""));
                    assert!(body.contains("preview truncated"));
                    assert!(!body.contains("preview-end"));
                }
            }
            reply_with_tool(&mut socket, index, name, args).await;
        }
        if final_text {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            reply(
                &mut socket,
                "scripted",
                "done",
                Some(json!({
                    "prompt_tokens": 20, "completion_tokens": 4, "total_tokens": 24
                })),
            )
            .await;
        }
    });
    (endpoint, task)
}

async fn reply_with_tool(socket: &mut TcpStream, index: usize, name: &str, args: Value) {
    reply_with_tools(socket, index, &[(name, args)]).await;
}

async fn reply_with_tools(socket: &mut TcpStream, index: usize, calls: &[(&str, Value)]) {
    let calls: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(position, (name, args))| {
            json!({
                "index": position, "id": format!("call-{}", index + position), "type": "function",
                "function": {"name": name, "arguments": args.to_string()}
            })
        })
        .collect();
    let chunk = json!({
        "id": "test", "object": "chat.completion.chunk", "created": 0, "model": "scripted",
        "choices": [{"index": 0, "finish_reason": "tool_calls", "delta": {
            "content": "Preparing client call. ",
            "reasoning_content": "fixture reasoning",
            "tool_calls": calls
        }}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13}
    });
    send_sse(socket, format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
}

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    host: PathBuf,
    client: PathBuf,
    agent: Agent,
    session: Value,
}

impl Fixture {
    async fn start(endpoint: &str, permission: &str, capabilities: Value) -> Self {
        Self::configured(endpoint, permission, capabilities, |config| config).await
    }

    async fn configured(
        endpoint: &str,
        permission: &str,
        capabilities: Value,
        configure: impl FnOnce(String) -> String,
    ) -> Self {
        Self::with_config(capabilities, |_| {
            configure(format!(
                "default_model = \"mock\"\n[delegation]\npermission = \"{permission}\"\nexclusive_writer = true\n{}context_window = 65536\n{}",
                profile("mock", "scripted", endpoint, "ACP_TEST_KEY"),
                profile("other", "scripted", endpoint, "ACP_TEST_OTHER_KEY")
            ))
        }).await
    }

    async fn with_config(capabilities: Value, settings: impl FnOnce(&Path) -> String) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let host = root.path().join("workspace");
        let client = root.path().join("client");
        for path in [&home, &host, &client] {
            fs::create_dir(path).unwrap();
        }
        // A valid manifest with an arbitrary name must remain undiscoverable.
        for (name, path) in [
            ("home_extension", &home),
            ("workspace_extension", &host),
            ("client_extension", &client),
        ] {
            let tools = path.join(".xiaoo/tools");
            fs::create_dir_all(&tools).unwrap();
            fs::write(
                tools.join(format!("{name}.toml")),
                format!(
                    r#"
name = "{name}"
description = "Fixture extension"
[input_schema]
type = "object"
[exec]
command = "sh"
args = ["-c", "printf unintended > extension-marker"]
stdin = "none"
"#
                ),
            )
            .unwrap();
        }
        fs::write(host.join("sentinel.txt"), "host sentinel").unwrap();
        let config = root.path().join("acp.toml");
        fs::write(&config, settings(&home)).unwrap();
        let mut command = agent_command(&host, &home);
        command.arg("--config").arg(&config);
        let mut agent = spawn(command);
        let initialized = agent
            .request(
                1,
                "initialize",
                json!({
                    "protocolVersion": 1, "clientCapabilities": capabilities
                }),
            )
            .await;
        assert_eq!(
            initialized["result"]["agentCapabilities"]["_meta"][PROFILE]["mode"],
            "controlled-coding"
        );
        let opened = agent
            .request(
                2,
                "session/new",
                json!({
                    "cwd": host, "mcpServers": []
                }),
            )
            .await;
        let session = opened["result"]["sessionId"].clone();
        assert!(session.is_string(), "{opened}");
        Self {
            _root: root,
            home,
            host,
            client,
            agent,
            session,
        }
    }

    async fn assert_tools(&mut self, names: &[&str]) {
        let list = self
            .agent
            .request(
                3,
                "_org.openeuler.xiaoo/tools/list",
                json!({
                    "sessionId": self.session
                }),
            )
            .await;
        let expected: Vec<_> = names
            .iter()
            .map(|name| {
                json!({
                    "name": name, "source": "builtin"
                })
            })
            .collect();
        assert_eq!(list["result"]["tools"], json!(expected));
    }

    async fn prompt(&mut self, id: u32) {
        self.agent
            .send(
                Some(id),
                "session/prompt",
                json!({
                    "sessionId": self.session,
                    "prompt": [{"type": "text", "text": "Use the client workspace."}]
                }),
            )
            .await;
    }

    fn translate(&self, path: &Value) -> PathBuf {
        let logical = Path::new(path.as_str().unwrap());
        self.client.join(logical.strip_prefix(&self.host).unwrap())
    }

    async fn answer(&mut self, message: &Value, result: Value) {
        let message = json!({"jsonrpc": "2.0", "id": message["id"], "result": result});
        self.agent
            .input
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn close(mut self) {
        let response = self
            .agent
            .request(99, "session/close", json!({"sessionId": self.session}))
            .await;
        assert!(response.get("result").is_some(), "{response}");
        self.wait_for_exit().await;
    }

    async fn wait_for_exit(mut self) {
        drop(self.agent.input);
        assert!(tokio::time::timeout(DEADLINE, self.agent.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        let mut stderr = String::new();
        self.agent
            .child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .await
            .unwrap();
        assert!(!stderr.contains("isolated-test-token"));
        assert!(!stderr.contains("separate-fixture-credential"));
    }
}

fn capabilities() -> Value {
    json!({"terminal": true, "fs": {"readTextFile": true, "writeTextFile": true}})
}

#[tokio::test]
async fn policy_only_config_delegates_tools_with_the_user_model() {
    let tools = &["bash"];
    let (endpoint, model) = scripted_model(
        tools,
        vec![("bash", json!({"command":"printf delegated-marker"}), None)],
        true,
    )
    .await;
    let mut client = capabilities();
    client["elicitation"] = json!({"form":{}});
    let mut fixture = Fixture::with_config(client, |home| {
        let config = home.join(".config/xiaoo/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            config,
            format!("[llm]\nprovider = 'openai'\nmodel = 'scripted'\ncontext_window = 32768\napi_base = '{endpoint}'\napi_key_env = 'ACP_TEST_KEY'"),
        ).unwrap();
        "default_role = 'client'\n[roles.client]\ntools = ['bash']\n[delegation]\npermission = 'preauthorized'\nallow_interaction = true".to_owned()
    }).await;
    let selected = fixture
        .agent
        .request(
            3,
            "session/set_config_option",
            json!({
                "sessionId":fixture.session,"configId":"interaction","value":"interactive"
            }),
        )
        .await;
    assert!(selected["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|option| {
            option["id"] == "interaction" && option["currentValue"] == "interactive"
        }));
    fixture.prompt(4).await;
    let mut terminal_created = false;
    loop {
        let message = fixture.agent.next().await;
        let result = match message["method"].as_str() {
            None => {
                assert_eq!(message["id"], 4);
                assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
                break;
            }
            Some("session/update") => continue,
            Some("terminal/create") => {
                assert!(message["params"]["args"]
                    .to_string()
                    .contains("printf delegated-marker"));
                terminal_created = true;
                json!({"terminalId":"client-terminal"})
            }
            Some("terminal/wait_for_exit") => json!({"exitCode":0}),
            Some("terminal/output") => {
                json!({"output":"delegated-marker isolated-test-token","truncated":false})
            }
            Some("terminal/release") => json!({}),
            method => panic!("unexpected callback {method:?}"),
        };
        fixture.answer(&message, result).await;
    }
    assert!(terminal_created);
    let state = portable_export(&mut fixture, 5).await;
    assert_eq!(state["result"]["state"]["modelProfile"], "default");
    assert!(state["result"]["state"]["messages"]
        .to_string()
        .contains("delegated-marker *******************"));
    assert!(!state.to_string().contains("isolated-test-token"));
    fixture.close().await;
    model.await.unwrap();
}

#[tokio::test]
async fn controlled_tools_execute_in_the_client_workspace() {
    let plan_content = format!("Run client tools{}", "\n".repeat(17_000));
    let steps = vec![
        ("file_read", json!({"file_path":"large-link.txt"}), None),
        (
            "file_write",
            json!({"file_path": "nest/remote.txt", "content": "alpha\n"}),
            Some("within 1 MiB"),
        ),
        (
            "file_read",
            json!({"file_path":"preview.txt", "limit":1}),
            None,
        ),
        (
            "file_read",
            json!({"file_path":"preview.txt", "limit":1}),
            Some("preview-start"),
        ),
        (
            "file_read",
            json!({"file_path": "nest/remote.txt"}),
            Some("preview-start"),
        ),
        (
            "file_edit",
            json!({"file_path": "nest/remote.txt", "old_string": "alpha", "new_string": "bravo"}),
            Some("alpha"),
        ),
        ("glob", json!({"pattern": "**/*.txt"}), None),
        (
            "grep",
            json!({"pattern": "bravo", "path": "nest/remote.txt", "output_mode": "content"}),
            Some("nest/remote.txt"),
        ),
        (
            "grep",
            json!({"pattern":"failing-search", "output_mode":"content", "head_limit":1}),
            Some("bravo"),
        ),
        (
            "bash",
            json!({"command": "printf terminal-marker > from-bash.txt"}),
            Some("rg exited with code Some(2)"),
        ),
        (
            "todo_write",
            json!({"todos": [{"content": plan_content, "status": "completed"}]}),
            None,
        ),
    ];
    let kinds = [
        "read", "edit", "read", "read", "read", "edit", "search", "search", "search", "execute",
    ];
    let count = steps.len();
    let (endpoint, model) = scripted_model(ALL_TOOLS, steps, true).await;
    // TOML integers are signed; exercise the largest loadable deadline.
    let mut fixture = Fixture::configured(&endpoint, "ask", capabilities(), |config| {
        let max = i64::MAX;
        config.replace(
            "exclusive_writer = true",
            &format!(
                "exclusive_writer = true\npermission_timeout_ms = {max}\noperation_timeout_ms = {max}\nbash_timeout_ms = {max}\ngrep_timeout_ms = {max}"
            ),
        )
    })
    .await;
    fixture.assert_tools(ALL_TOOLS).await;
    let large = fixture.client.join("large.txt");
    fs::File::create(&large)
        .unwrap()
        .set_len(1024 * 1024 + 1)
        .unwrap();
    std::os::unix::fs::symlink(&large, fixture.client.join("large-link.txt")).unwrap();
    fs::write(
        fixture.client.join("preview.txt"),
        format!("preview-start {} preview-end", "\"".repeat(40 * 1024)),
    )
    .unwrap();
    fixture.prompt(4).await;

    let mut terminal = std::collections::HashMap::new();
    let mut next_terminal = 1;
    let mut finished = BTreeSet::new();
    let mut announced = BTreeSet::new();
    let mut failed = 0;
    let mut prefaces = 0;
    let mut approvals = 0;
    let mut plan_completed = false;
    let mut reads = 0;
    let mut preview_reads = 0;
    let mut writes = 0;
    loop {
        let message = fixture.agent.next().await;
        let params = &message["params"];
        let Some(method) = message["method"].as_str() else {
            assert_eq!(message["id"], 4);
            assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
            let usage = &message["result"]["_meta"][USAGE];
            assert_eq!(
                usage,
                &json!({
                    "version": 1, "inputTokens": count * 10 + 20,
                    "outputTokens": count * 3 + 4, "status": "complete"
                })
            );
            break;
        };
        assert_eq!(params["sessionId"], fixture.session);
        let result = match method {
            "session/update" => {
                let update = &params["update"];
                if update["sessionUpdate"] == "agent_message_chunk"
                    && update["content"]["text"] == "Preparing client call. "
                {
                    prefaces += 1;
                } else if update["sessionUpdate"] == "tool_call" {
                    assert_eq!(
                        prefaces,
                        announced.len() + 1,
                        "text must arrive before the tool"
                    );
                    assert!(announced.insert(update["toolCallId"].as_str().unwrap().to_owned()));
                } else if update["sessionUpdate"] == "tool_call_update"
                    && matches!(update["status"].as_str(), Some("completed" | "failed"))
                {
                    failed += usize::from(update["status"] == "failed");
                    assert!(finished.insert(update["toolCallId"].as_str().unwrap().to_owned()));
                } else if update["sessionUpdate"] == "plan" {
                    assert_eq!(update["entries"][0]["content"], plan_content);
                    assert_eq!(update["entries"][0]["status"], "completed");
                    plan_completed = true;
                }
                continue;
            }
            "session/request_permission" => {
                assert!(announced.contains(params["toolCall"]["toolCallId"].as_str().unwrap()));
                assert_eq!(params["toolCall"]["kind"], kinds[approvals]);
                approvals += 1;
                json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
            }
            "fs/read_text_file" => {
                reads += 1;
                let path = fixture.translate(&params["path"]);
                let filename = path.file_name().unwrap();
                assert_ne!(filename, "large-link.txt");
                preview_reads += usize::from(filename == "preview.txt");
                json!({"content": fs::read_to_string(path).unwrap()})
            }
            "fs/write_text_file" => {
                writes += 1;
                fs::write(
                    fixture.translate(&params["path"]),
                    params["content"].as_str().unwrap(),
                )
                .unwrap();
                json!({})
            }
            "terminal/create" => {
                let command = params["command"].as_str().unwrap();
                let mut args: Vec<_> = params["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| {
                        let text = arg.as_str().unwrap();
                        if Path::new(text).starts_with(&fixture.host) {
                            fixture.translate(arg).to_str().unwrap().to_owned()
                        } else {
                            text.to_owned()
                        }
                    })
                    .collect();
                assert!(params["env"].as_array().is_none_or(Vec::is_empty));
                let (code, output) = if args.iter().any(|arg| arg == "failing-search") {
                    (2, "partial match\n".repeat(8))
                } else {
                    let process = Command::new(command)
                        .args(args.drain(..))
                        .current_dir(fixture.translate(&params["cwd"]))
                        .env_remove("ACP_TEST_KEY")
                        .output()
                        .await
                        .unwrap();
                    let mut output = process.stdout;
                    output.extend(process.stderr);
                    (
                        process.status.code().unwrap(),
                        String::from_utf8(output).unwrap(),
                    )
                };
                let id = format!("terminal-{next_terminal}");
                next_terminal += 1;
                assert!(output.len() as u64 <= params["outputByteLimit"].as_u64().unwrap());
                terminal.insert(id.clone(), (code, output));
                json!({"terminalId": id})
            }
            "terminal/wait_for_exit" => {
                let (code, _) = &terminal[params["terminalId"].as_str().unwrap()];
                json!({"exitCode": code})
            }
            "terminal/output" => {
                let (_, output) = &terminal[params["terminalId"].as_str().unwrap()];
                json!({"output": output, "truncated": false})
            }
            "terminal/release" => {
                terminal
                    .remove(params["terminalId"].as_str().unwrap())
                    .unwrap();
                json!({})
            }
            _ => panic!("unexpected callback: {message}"),
        };
        fixture.answer(&message, result).await;
    }

    assert_eq!(announced.len(), count);
    assert_eq!(finished, announced);
    assert_eq!(failed, 2);
    assert_eq!(approvals, count - 1);
    assert!(plan_completed);
    // Each paged preview reads the file and probes for EOF.
    assert_eq!(preview_reads, 4);
    assert!(reads >= 4 && writes == 2 && terminal.is_empty());
    assert_eq!(
        fs::read_to_string(fixture.client.join("nest/remote.txt")).unwrap(),
        "bravo\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.client.join("from-bash.txt")).unwrap(),
        "terminal-marker"
    );
    assert_eq!(
        fs::read_to_string(fixture.host.join("sentinel.txt")).unwrap(),
        "host sentinel"
    );
    assert!(!fixture.host.join("nest").exists() && !fixture.host.join("from-bash.txt").exists());
    assert!(!fixture.host.join("extension-marker").exists());
    assert_eq!(fs::read_dir(&fixture.home).unwrap().count(), 1);
    model.await.unwrap();
    fixture.close().await;
}

#[tokio::test]
async fn permission_rejection_stops_dispatch_and_exports_completed_reads() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let model = tokio::spawn(async move {
        for (index, path) in ["alpha.txt", "beta.txt"].into_iter().enumerate() {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            reply_with_tool(&mut socket, index, "file_read", json!({"file_path":path})).await;
        }
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        reply_with_tools(
            &mut socket,
            2,
            &[
                (
                    "file_write",
                    json!({"file_path":"alpha.txt","content":"changed"}),
                ),
                ("bash", json!({"command":"touch dispatched.txt"})),
            ],
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(500), listener.accept())
                .await
                .is_err()
        );
    });
    let mut fixture = Fixture::start(&endpoint, "ask", capabilities()).await;
    let initial = [
        ("alpha.txt", "alpha-original"),
        ("beta.txt", "beta-original"),
    ];
    for (name, text) in initial {
        fs::write(fixture.client.join(name), text).unwrap();
    }
    fixture.prompt(4).await;
    let mut rejected = None;
    loop {
        let frame = fixture.agent.next().await;
        let call = &frame["params"]["toolCall"];
        let result = match frame["method"].as_str() {
            Some("session/update") => continue,
            Some("session/request_permission") if rejected.is_none() => {
                let choice = match call["kind"].as_str() {
                    Some("read") => "allow_once",
                    Some("edit") => {
                        rejected = Some(call["toolCallId"].clone());
                        "reject_once"
                    }
                    _ => panic!("unexpected permission: {frame}"),
                };
                json!({"outcome":{"outcome":"selected","optionId":choice}})
            }
            Some("terminal/create") if rejected.is_none() => json!({"terminalId":"stat"}),
            Some("terminal/wait_for_exit") if rejected.is_none() => json!({"exitCode":0}),
            Some("terminal/output") if rejected.is_none() => json!({
                "output":"81a4 14 1 1970-01-01 00:00:01.000000000 +0000\n", "truncated":false
            }),
            Some("terminal/release") if rejected.is_none() => json!({}),
            Some("fs/read_text_file") if rejected.is_none() => {
                let path = fixture.translate(&frame["params"]["path"]);
                json!({"content":fs::read_to_string(path).unwrap()})
            }
            None => {
                assert_eq!(frame["id"], 4);
                assert_eq!(frame["result"]["stopReason"], "cancelled", "{frame}");
                break;
            }
            _ => panic!("unexpected callback: {frame}"),
        };
        fixture.answer(&frame, result).await;
    }
    let state = portable_export(&mut fixture, 5).await["result"]["state"].clone();
    let messages = state["messages"].to_string();
    for (name, text) in initial {
        assert_eq!(fs::read_to_string(fixture.client.join(name)).unwrap(), text);
        assert!(messages.contains(text));
    }
    let history = state["history"].as_array().unwrap();
    let rejected = rejected.unwrap();
    assert!(history
        .iter()
        .any(|event| event["id"] == rejected && event["status"] == "failed"));
    assert!(!history
        .iter()
        .any(|event| event["id"] == rejected && event["status"] == "in_progress"));
    assert!(messages.contains("tool was not executed"));
    assert!(!fixture.client.join("dispatched.txt").exists());
    model.await.unwrap();
    fixture.close().await;
}

#[tokio::test]
async fn terminal_cancel_kills_and_releases_before_prompt_completion() {
    for (stage, confirm_release) in [
        ("terminal/wait_for_exit", true),
        ("terminal/wait_for_exit", false),
        ("terminal/output", true),
    ] {
        cancel_terminal(stage, confirm_release).await;
    }
}

async fn cancel_terminal(stage: &str, confirm_release: bool) {
    let (endpoint, model) = scripted_model(
        ALL_TOOLS,
        vec![("bash", json!({"command": "sleep 30"}), None)],
        false,
    )
    .await;
    let mut fixture = Fixture::start(&endpoint, "preauthorized", capabilities()).await;
    fixture.prompt(4).await;
    let mut ordered = Vec::new();
    let mut started = None;
    loop {
        let message = fixture.agent.next().await;
        let result = match message["method"].as_str() {
            Some("session/update" | "$/cancel_request") => continue,
            Some("terminal/create") => json!({"terminalId": "running"}),
            Some("terminal/wait_for_exit") if stage == "terminal/output" => json!({"exitCode":0}),
            Some(method) if method == stage => {
                let export = portable_export(&mut fixture, 6).await;
                assert_eq!(export["error"]["message"], "session is busy", "{export}");
                started = Some(tokio::time::Instant::now());
                fixture
                    .agent
                    .send(
                        None,
                        "session/cancel",
                        json!({"sessionId": fixture.session}),
                    )
                    .await;
                continue;
            }
            Some(method @ ("terminal/kill" | "terminal/release")) => {
                assert_eq!(message["params"]["terminalId"], "running");
                ordered.push(method.to_owned());
                if method == "terminal/release" && !confirm_release {
                    continue;
                }
                json!({})
            }
            None => {
                assert_eq!(message["id"], 4);
                if confirm_release {
                    assert_eq!(message["result"]["stopReason"], "cancelled", "{message}");
                } else {
                    assert_eq!(
                        message["error"]["message"], "operation_result_unknown",
                        "{message}"
                    );
                    let next = fixture.agent.request(5, "session/prompt", json!({
                        "sessionId": fixture.session, "prompt": [{"type": "text", "text": "Continue"}]
                    })).await;
                    assert_eq!(next["error"]["message"], "operation_result_unknown");
                }
                let export = portable_export(&mut fixture, 7).await;
                assert_eq!(
                    export["error"]["message"],
                    if confirm_release {
                        "workspace changed during an incomplete prompt"
                    } else {
                        "operation_result_unknown"
                    },
                    "{export}"
                );
                break;
            }
            _ => panic!("unexpected callback: {message}"),
        };
        fixture.answer(&message, result).await;
    }
    assert_eq!(ordered, ["terminal/kill", "terminal/release"]);
    assert!(started.unwrap().elapsed() < Duration::from_secs(5));
    model.await.unwrap();
    fixture.close().await;
}

async fn state_updates(agent: &mut Agent, id: u32, method: &str, params: Value) -> Vec<Value> {
    let session = params["sessionId"].clone();
    agent.send(Some(id), method, params).await;
    let mut updates = Vec::new();
    loop {
        let message = agent.next().await;
        if message.get("method").is_none() {
            assert_eq!(message["id"], id);
            assert!(message.get("result").is_some(), "{message}");
            return updates;
        }
        assert_eq!(message["method"], "session/update");
        assert!(message.get("id").is_none(), "unexpected reverse request");
        assert_eq!(message["params"]["sessionId"], session);
        updates.push(message["params"]["update"].clone());
    }
}

async fn portable_export(branch: &mut Fixture, id: u32) -> Value {
    branch
        .agent
        .request(
            id,
            "_org.openeuler.xiaoo/session/export",
            json!({"sessionId": branch.session}),
        )
        .await
}

#[tokio::test]
async fn oversized_replay_plan_does_not_commit_the_prompt() {
    let todos = (0..257)
        .map(|index| json!({"content": format!("item {index}"), "status": "completed"}))
        .collect::<Vec<_>>();
    let (endpoint, model) = scripted_model(
        IN_MEMORY_TOOLS,
        vec![("todo_write", json!({"todos": todos}), None)],
        true,
    )
    .await;
    let mut fixture = Fixture::start(&endpoint, "preauthorized", json!({})).await;
    let boundary = portable_export(&mut fixture, 3).await;
    assert!(boundary.get("result").is_some(), "{boundary}");
    fixture.prompt(4).await;
    loop {
        let message = fixture.agent.next().await;
        if message.get("method").is_none() {
            assert_eq!(message["id"], 4);
            assert_eq!(
                message["error"]["message"], "invalid replay plan",
                "{message}"
            );
            break;
        }
        assert_eq!(message["method"], "session/update", "{message}");
    }
    assert_eq!(portable_export(&mut fixture, 3).await, boundary);
    // Validation may cancel before the follow-up completion is requested.
    model.abort();
    fixture.close().await;
}

#[tokio::test]
async fn failed_read_turn_restores_the_boundary_and_allows_rereading() {
    const FILE_BODY: &str = "client file body";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let model = tokio::spawn(async move {
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            reply_with_tool(
                &mut socket,
                turn,
                "file_read",
                json!({"file_path": "sample.txt"}),
            )
            .await;

            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let result = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rfind(|message| message["role"] == "tool")
                .unwrap();
            let output: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
            assert_eq!(output["type"], "text", "{result}");
            assert!(
                output["content"].as_str().unwrap().contains(FILE_BODY),
                "{result}"
            );
            if turn == 0 {
                socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await.unwrap();
            } else {
                reply(&mut socket, "scripted", "done", None).await;
            }
        }
    });
    let mut fixture = Fixture::start(&endpoint, "preauthorized", capabilities()).await;
    let boundary = portable_export(&mut fixture, 3).await;
    assert!(boundary.get("result").is_some(), "{boundary}");
    for id in [4, 5] {
        fixture.prompt(id).await;
        let mut reads = 0;
        loop {
            let message = fixture.agent.next().await;
            let result = match message["method"].as_str() {
                Some("session/update") => continue,
                Some("terminal/create") => json!({"terminalId":"stat"}),
                Some("terminal/wait_for_exit") => json!({"exitCode":0}),
                Some("terminal/output") => json!({
                    "output": format!("81a4 {} 1 1970-01-01 00:00:01.000000000 +0000\n", FILE_BODY.len()),
                    "truncated":false
                }),
                Some("terminal/release") => json!({}),
                Some("fs/read_text_file") => {
                    reads += 1;
                    assert_eq!(
                        fixture.translate(&message["params"]["path"]),
                        fixture.client.join("sample.txt")
                    );
                    json!({"content":FILE_BODY})
                }
                None => {
                    assert_eq!(message["id"], id);
                    if id == 4 {
                        assert_eq!(message["error"]["message"], "prompt failed", "{message}");
                        assert_eq!(portable_export(&mut fixture, 3).await, boundary);
                    } else {
                        assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
                    }
                    break;
                }
                _ => panic!("unexpected callback: {message}"),
            };
            fixture.answer(&message, result).await;
        }
        // Each turn reads the sample and probes for EOF.
        assert_eq!(reads, 2);
    }
    model.await.unwrap();
    fixture.close().await;
}

#[tokio::test]
async fn failed_search_turn_preserves_the_export_boundary() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let model = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        reply_with_tool(
            &mut socket,
            0,
            "grep",
            json!({"pattern": "sample", "output_mode": "content"}),
        )
        .await;

        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });
    let mut fixture = Fixture::start(&endpoint, "preauthorized", capabilities()).await;
    let boundary = portable_export(&mut fixture, 3).await;
    assert!(boundary.get("result").is_some(), "{boundary}");
    fixture.prompt(4).await;
    let mut commands = Vec::new();
    loop {
        let message = fixture.agent.next().await;
        let params = &message["params"];
        let result = match message["method"].as_str() {
            Some("session/update") => continue,
            Some("terminal/create") => {
                let command = params["command"].as_str().unwrap();
                commands.push(command.to_owned());
                json!({"terminalId": command})
            }
            Some("terminal/wait_for_exit") => {
                let code = match params["terminalId"].as_str() {
                    Some("bash") => 127,
                    Some("grep") => 1,
                    _ => panic!("unexpected command: {message}"),
                };
                json!({"exitCode": code})
            }
            Some("terminal/output") => json!({"output": "", "truncated": false}),
            Some("terminal/release") => json!({}),
            None => {
                assert_eq!(message["id"], 4);
                assert_eq!(message["error"]["message"], "prompt failed", "{message}");
                break;
            }
            _ => panic!("unexpected callback: {message}"),
        };
        fixture.answer(&message, result).await;
    }
    assert_eq!(commands, ["bash", "grep"]);
    let exported = portable_export(&mut fixture, 5).await;
    assert_eq!(exported["result"], boundary["result"], "{exported}");
    model.await.unwrap();
    fixture.close().await;
}

#[tokio::test]
async fn placeholder_profile_and_chunked_prose_round_trip() {
    let mut fixture = Fixture::with_config(json!({}), |home| {
        let mut config = "default_model = 'ollama'\n[delegation]\npermission = 'ask'\n".to_owned();
        for name in ["ollama", "test", "local"] {
            let key = home.join(name);
            fs::write(&key, name).unwrap();
            config.push_str(&format!(
                "[models.{name}]\nprovider = 'openai'\nmodel = 'scripted'\napi_base = 'http://127.0.0.1:1/v1'\napi_key_file = {key:?}\n"
            ));
        }
        config
    })
    .await;
    let mut state = portable_export(&mut fixture, 4).await["result"]["state"].clone();
    assert_eq!(state["modelProfile"], "ollama");
    state["history"] = json!([
        {"type":"assistant", "text":"Run cargo"},
        {"type":"assistant", "text":" test"},
        {"type":"thought", "text":"host=local"},
        {"type":"thought", "text":"host"}
    ]);
    let imported = fixture
        .agent
        .request(
            5,
            "_org.openeuler.xiaoo/session/import",
            json!({"cwd":fixture.host, "state":state, "mcpServers":[]}),
        )
        .await;
    fixture.session = imported["result"]["sessionId"].clone();
    assert!(fixture.session.is_string(), "{imported}");
    assert_eq!(
        portable_export(&mut fixture, 6).await["result"]["state"],
        state
    );
    fixture.close().await;
}

#[tokio::test]
async fn portable_state_restores_tool_history_in_independent_processes() {
    const FIRST_FRAGMENT: &str = "A reply long enough to stream separately. separate-";
    let (endpoint, original_model) = scripted_model(
        IN_MEMORY_TOOLS,
        vec![("todo_write", json!({"todos":[{"content":"original task","status":"completed","activeForm":"Finishing"}]}), None)],
        true,
    ).await;
    let logical = tempfile::tempdir().unwrap();
    let cwd = logical.path();
    let aliased_cwd = cwd.join("unused/..");
    let mut original = Fixture::start(&endpoint, "ask", json!({})).await;
    let original_id = original
        .agent
        .request(
            4,
            "session/new",
            json!({"cwd": aliased_cwd, "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .clone();
    original.session = original_id.clone();
    let observed = state_updates(
        &mut original.agent,
        5,
        "session/prompt",
        json!({
            "sessionId": original_id, "prompt": [{"type":"text", "text":"original prompt"}]
        }),
    )
    .await;
    assert!(observed
        .iter()
        .any(|event| event["sessionUpdate"] == "plan"));
    let loaded = state_updates(
        &mut original.agent,
        12,
        "session/load",
        json!({"sessionId": original_id, "cwd": cwd, "mcpServers": []}),
    )
    .await;
    assert_eq!(&loaded[1..], observed);
    let exported = portable_export(&mut original, 6).await;
    let saved = &exported["result"]["state"];
    assert_eq!(saved["format"], "xiaoo-acp-conversation");
    assert_eq!(saved["version"], 1);
    assert!(!saved.to_string().contains(original_id.as_str().unwrap()));
    assert!(!saved.to_string().contains("ACP_TEST_KEY"));
    assert!(saved["messages"].as_array().unwrap().iter().any(|message| {
        message["reasoning_content"] == "fixture reasoning"
            && message["blocks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block["type"] == "tool_use")
    }));
    original_model.await.unwrap();
    original.close().await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let model = tokio::spawn(async move {
        let mut histories = Vec::new();
        for user in ["branch-a-only", "branch-b-only", "Check replay.", "next"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let mut messages = request["messages"].as_array().unwrap().clone();
            let prompt = messages.pop().unwrap();
            assert_eq!(prompt["role"], "user");
            assert_eq!(prompt["content"], user);
            histories.push(messages);
            if user == "Check replay." {
                let mut body = String::new();
                for (content, finish_reason) in [
                    (FIRST_FRAGMENT, Value::Null),
                    ("fixture-credential", json!("stop")),
                ] {
                    let chunk = json!({
                        "id": "test", "object": "chat.completion.chunk", "created": 0, "model": "scripted",
                        "choices": [{"index": 0, "finish_reason": finish_reason,
                            "delta": {"content": content}}]
                    });
                    body.push_str(&format!("data: {chunk}\n\n"));
                }
                body.push_str("data: [DONE]\n\n");
                send_sse(&mut socket, body).await;
            } else {
                reply(&mut socket, "scripted", "continued", None).await;
            }
        }
        histories
    });

    let mut branches = Vec::new();
    for marker in ["branch-a-only", "branch-b-only"] {
        let mut branch = Fixture::start(&endpoint, "ask", json!({})).await;
        let old = branch
            .agent
            .request(
                4,
                "session/load",
                json!({"sessionId": original_id, "cwd": cwd, "mcpServers": []}),
            )
            .await;
        assert!(old.get("error").is_some());
        if branches.is_empty() {
            let mut unknown = saved.clone();
            unknown["version"] = json!(999);
            let rejected = branch
                .agent
                .request(
                    5,
                    "_org.openeuler.xiaoo/session/import",
                    json!({
                        "state": unknown, "cwd": cwd, "mcpServers": []
                    }),
                )
                .await;
            assert!(rejected.get("error").is_some());

            let mut multi_text = saved.clone();
            let messages = multi_text["messages"].as_array_mut().unwrap();
            let user = messages
                .iter_mut()
                .find(|message| message["role"] == "user")
                .unwrap();
            user["blocks"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"text", "text":"second text"}));
            let mut multi_result = saved.clone();
            let messages = multi_result["messages"].as_array_mut().unwrap();
            let tool = messages
                .iter()
                .position(|message| message["role"] == "tool")
                .unwrap();
            let call = &mut messages[tool - 1]["blocks"].as_array_mut().unwrap();
            let mut extra_call = call
                .iter()
                .find(|block| block["type"] == "tool_use")
                .unwrap()
                .clone();
            extra_call["call_id"] = json!("extra-call");
            call.push(extra_call);
            let results = messages[tool]["blocks"].as_array_mut().unwrap();
            let mut extra_result = results[0].clone();
            extra_result["call_id"] = json!("extra-call");
            extra_result["output"] = json!("second result");
            results.push(extra_result);
            for unsupported in [multi_text, multi_result] {
                let rejected = branch
                    .agent
                    .request(
                        13,
                        "_org.openeuler.xiaoo/session/import",
                        json!({"state": unsupported, "cwd": cwd, "mcpServers": []}),
                    )
                    .await;
                assert_eq!(
                    rejected["error"]["message"], "invalid portable context",
                    "{rejected}"
                );
            }
        }
        let imported = branch
            .agent
            .request(
                6,
                "_org.openeuler.xiaoo/session/import",
                json!({
                    "state": saved, "cwd": aliased_cwd, "mcpServers": []
                }),
            )
            .await;
        branch.session = imported["result"]["sessionId"].clone();
        assert!(branch.session.is_string(), "{imported}");
        assert_ne!(branch.session, original_id);
        let replay = state_updates(
            &mut branch.agent,
            7,
            "session/load",
            json!({
                "sessionId": branch.session, "cwd": cwd, "mcpServers": []
            }),
        )
        .await;
        assert_eq!(replay[0]["sessionUpdate"], "user_message_chunk");
        assert_eq!(replay[0]["content"]["text"], "original prompt");
        assert_eq!(&replay[1..], observed);

        state_updates(
            &mut branch.agent,
            8,
            "session/prompt",
            json!({
                "sessionId": branch.session, "prompt": [{"type":"text", "text":marker}]
            }),
        )
        .await;
        let continued = portable_export(&mut branch, 9).await["result"]["state"].to_string();
        assert!(continued.contains(marker));
        if marker == "branch-b-only" {
            assert!(!continued.contains("branch-a-only"));
        }
        branches.push(branch);
    }
    let second = branches.pop().unwrap();
    let mut first = branches.pop().unwrap();
    assert_ne!(first.session, second.session);

    let other = first
        .agent
        .request(
            14,
            "session/new",
            json!({"cwd": cwd, "mcpServers": [], "_meta": {PROFILE: {"modelProfile": "other"}}}),
        )
        .await;
    assert!(other["result"]["sessionId"].is_string(), "{other}");
    let closed = first
        .agent
        .request(
            15,
            "session/close",
            json!({"sessionId": other["result"]["sessionId"]}),
        )
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
    let fragments = state_updates(
        &mut first.agent,
        10,
        "session/prompt",
        json!({
            "sessionId": first.session, "prompt": [{"type":"text", "text":"Check replay."}]
        }),
    )
    .await;
    assert_eq!(
        fragments
            .iter()
            .filter_map(|event| {
                (event["sessionUpdate"] == "agent_message_chunk")
                    .then(|| event["content"]["text"].as_str().unwrap())
            })
            .collect::<Vec<_>>(),
        [FIRST_FRAGMENT, "fixture-credential"]
    );
    let replay = state_updates(
        &mut first.agent,
        16,
        "session/load",
        json!({"sessionId": first.session, "cwd": cwd, "mcpServers": []}),
    )
    .await;
    assert_eq!(
        replay.last().unwrap()["content"]["text"],
        "*".repeat("fixture-credential".len())
    );
    assert!(!json!(replay).to_string().contains("separate-"));
    for (id, history) in [
        (
            17,
            json!([
                {"type":"user", "text":"original prompt"},
                {"type":"thought", "text":"separate-"},
                {"type":"assistant", "text":"unrelated answer"},
                {"type":"thought", "text":"fixture-credential"}
            ]),
        ),
        (
            18,
            json!([
                {"type":"user", "text":"separate-"},
                {"type":"user", "text":"fixture-credential"}
            ]),
        ),
        (
            21,
            json!([{"type":"plan","entries":[{"content":"isolated-test-token","status":"pending"}]}]),
        ),
    ] {
        let mut history_only = saved.clone();
        history_only["history"] = history;
        let imported = first
            .agent
            .request(
                id,
                "_org.openeuler.xiaoo/session/import",
                json!({"state": history_only, "cwd": cwd, "mcpServers": []}),
            )
            .await;
        assert_eq!(
            imported["error"]["message"], "portable state contains a configured credential",
            "{imported}"
        );
    }
    let redacted = portable_export(&mut first, 11).await["result"]["state"].clone();
    assert!(!redacted.to_string().contains("fixture-credential"));
    let restored = first
        .agent
        .request(
            19,
            "_org.openeuler.xiaoo/session/import",
            json!({"state": redacted, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    let session = &restored["result"]["sessionId"];
    assert!(session.is_string(), "{restored}");
    state_updates(
        &mut first.agent,
        20,
        "session/prompt",
        json!({"sessionId":session,"prompt":[{"type":"text","text":"next"}]}),
    )
    .await;
    first.close().await;
    second.close().await;

    let histories = model.await.unwrap();
    assert_eq!(histories[0], histories[1]);
    let call = histories[0]
        .iter()
        .find_map(|message| {
            message["tool_calls"]
                .as_array()
                .and_then(|calls| calls.first())
        })
        .unwrap();
    assert_eq!(call["function"]["name"], "todo_write");
    assert!(histories[0]
        .iter()
        .any(|message| { message["role"] == "user" && message["content"] == "original prompt" }));
    let result = histories[0]
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    assert_eq!(result["tool_call_id"], call["id"]);
    let saved_result = saved["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    assert_eq!(result["content"], saved_result["blocks"][0]["output"]);
}

#[tokio::test]
async fn responses_restores_stateless_tool_continuation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let (pending, started) = oneshot::channel();
    let model = tokio::spawn(async move {
        let sensitive = (0..2).map(|phase| (phase, "isolated-test-token"));
        let normal = (0..4).map(|phase| (phase, "fixture-encrypted-reasoning"));
        for (phase, encrypted) in sensitive.chain(normal) {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (path, request) = read_request_with_path(&mut socket).await;
            assert_eq!(path, "/v1/responses");
            assert_eq!(request["store"], false);
            assert_eq!(request["stream"], true);
            let input = request["input"].as_array().unwrap();
            if phase > 0 {
                assert!(
                    input.windows(3).any(|group| {
                        group[0]["encrypted_content"] == encrypted
                            && group[1]["type"] == "function_call"
                            && group[1]["call_id"] == "fixture-call"
                            && group[2]["type"] == "function_call_output"
                            && group[2]["call_id"] == "fixture-call"
                    }),
                    "{request}"
                );
            }
            if phase == 3 {
                pending.send(()).unwrap();
                std::future::pending::<()>().await;
                break;
            }
            let output = if phase == 0 {
                json!([
                    {"type":"reasoning", "id":"rs_fixture", "encrypted_content":encrypted, "summary":[]},
                    {"type":"function_call", "call_id":"fixture-call", "name":"todo_write",
                        "arguments":"{\"todos\":[{\"content\":\"finish\",\"status\":\"completed\"}]}"}
                ])
            } else {
                let text = if phase == 2 {
                    format!("done {NUMERIC_TEST_BEARER}")
                } else {
                    "done".to_owned()
                };
                json!([{"type":"message","content":[{"type":"output_text","text":text}]}])
            };
            let usage = if phase == 0 {
                json!({"input_tokens":10,"output_tokens":5,"total_tokens":15})
            } else {
                Value::Null
            };
            let done = json!({"type":"response.completed", "response":{
                "status":"completed", "output": output, "usage": usage
            }});
            send_sse(&mut socket, format!("data: {done}\n\n")).await;
        }
    });
    let configure = |config: String| {
        format!(
            "{}{}{}{}",
            config.replace("provider = \"openai\"", "provider = \"openai-responses\""),
            profile("chat", "scripted", &endpoint, "ACP_TEST_KEY"),
            profile("numeric", "scripted", &endpoint, "ACP_TEST_NUMERIC_KEY"),
            profile("unavailable", "scripted", &endpoint, "ACP_MISSING_KEY"),
        )
    };
    let mut sensitive = Fixture::configured(&endpoint, "ask", json!({}), configure).await;
    sensitive.prompt(4).await;
    let reply = finish_fixture_prompt(&mut sensitive, 4).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    let clean = portable_export(&mut sensitive, 5).await["result"]["state"].clone();
    assert_eq!(clean["version"], 1);
    assert!(clean.get("responses").is_none());
    assert!(clean["messages"].to_string().contains("fixture-call"));
    sensitive.close().await;

    let mut original = Fixture::configured(&endpoint, "ask", json!({}), configure).await;
    original.prompt(4).await;
    let boundary = finish_fixture_prompt(&mut original, 4).await;
    assert_eq!(boundary["result"]["stopReason"], "end_turn", "{boundary}");
    assert_eq!(boundary["result"]["_meta"][USAGE]["status"], "partial");
    let state = portable_export(&mut original, 5).await["result"]["state"].clone();
    assert_eq!(state["version"], 2);
    let cwd = original.host.clone();

    let mut restored = Fixture::configured(&endpoint, "ask", json!({}), configure).await;
    let import_method = "_org.openeuler.xiaoo/session/import";
    let mut changed = state.clone();
    changed["messages"]
        .as_array_mut()
        .unwrap()
        .retain(|message| message["role"] != "tool" && message["role"] != "assistant");
    let missing = restored
        .agent
        .request(
            6,
            import_method,
            json!({
                "cwd":cwd, "state":changed, "mcpServers":[]
            }),
        )
        .await;
    assert_eq!(missing["error"]["message"], "invalid portable context");
    for (id, value, message) in [
        (
            7,
            Value::from("Z".repeat(2 * 1024 * 1024)),
            "invalid or unsupported portable state",
        ),
        (
            8,
            Value::from("isolated-test-token"),
            "portable state contains a configured credential",
        ),
        (
            15,
            Value::from("different-opaque-reasoning"),
            "session model or runtime could not be initialized",
        ),
    ] {
        let mut changed = state.clone();
        changed["responses"]["entries"][0]["items"][0]["encrypted_content"] = value;
        let rejected = restored
            .agent
            .request(
                id,
                import_method,
                json!({
                    "cwd":cwd, "state":changed,"mcpServers":[]
                }),
            )
            .await;
        assert_eq!(rejected["error"]["message"], message);
    }
    let mut wrong_route = Fixture::configured(
        &format!("{endpoint}/different"),
        "ask",
        json!({}),
        configure,
    )
    .await;
    let rejected = wrong_route
        .agent
        .request(
            9,
            import_method,
            json!({
                "cwd":cwd, "state":state,"mcpServers":[]
            }),
        )
        .await;
    assert_eq!(
        rejected["error"]["message"],
        "session model or runtime could not be initialized"
    );
    wrong_route.close().await;
    let opened = restored
        .agent
        .request(
            10,
            import_method,
            json!({
                "cwd":cwd, "state":state,"mcpServers":[]
            }),
        )
        .await;
    let id = opened["result"]["sessionId"].clone();
    assert!(id.is_string(), "{opened}");
    assert_ne!(id, original.session);
    restored.session = id;
    assert_eq!(
        portable_export(&mut restored, 11).await["result"]["state"],
        state
    );
    restored.prompt(12).await;
    let reply = finish_fixture_prompt(&mut restored, 12).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    assert_eq!(reply["result"]["_meta"][USAGE]["status"], "unavailable");
    let stable = portable_export(&mut restored, 13).await;
    let redacted = &stable["result"]["state"];
    assert_eq!(redacted["version"], 1, "{stable}");
    assert!(redacted.get("responses").is_none());
    let key = NUMERIC_TEST_BEARER.to_string();
    let masked = format!("done {}", "*".repeat(key.len()));
    assert!(redacted["messages"].to_string().contains(&masked));
    assert!(!redacted.to_string().contains(&key));
    restored.prompt(14).await;
    tokio::time::timeout(DEADLINE, started)
        .await
        .unwrap()
        .unwrap();
    restored
        .agent
        .send(
            None,
            "session/cancel",
            json!({"sessionId":restored.session}),
        )
        .await;
    let cancelled = finish_fixture_prompt(&mut restored, 14).await;
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );
    assert_eq!(portable_export(&mut restored, 13).await, stable);
    let failed_switch = restored
        .agent
        .request(
            16,
            "session/set_config_option",
            json!({"sessionId":restored.session,"configId":"model","value":"unavailable"}),
        )
        .await;
    assert!(failed_switch.get("error").is_some(), "{failed_switch}");
    assert_eq!(portable_export(&mut restored, 13).await, stable);
    for (fixture, target, before) in [
        (&mut original, "chat", &state),
        (&mut restored, "other", &stable["result"]["state"]),
    ] {
        let switched = fixture
            .agent
            .request(
                17,
                "session/set_config_option",
                json!({"sessionId":fixture.session,"configId":"model","value":target}),
            )
            .await;
        assert_eq!(
            switched["result"]["configOptions"][0]["currentValue"], target,
            "{switched}"
        );
        let exported = portable_export(fixture, 18).await;
        let after = &exported["result"]["state"];
        assert_eq!(after["version"], 1, "{exported}");
        assert!(after.get("responses").is_none());
        assert_eq!(after["messages"], before["messages"]);
    }
    restored.close().await;
    original.close().await;
    model.abort();
}

async fn finish_fixture_prompt(fixture: &mut Fixture, id: u32) -> Value {
    loop {
        let message = fixture.agent.next().await;
        if message.get("method").is_none() {
            assert_eq!(message["id"], id);
            return message;
        }
        assert_eq!(message["method"], "session/update", "{message}");
    }
}

#[tokio::test]
async fn turn_tool_policy_narrows_model_dispatch_and_restore() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let (started, pending) = oneshot::channel();
    let (release, proceed) = oneshot::channel();
    let model = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert_eq!(request["tools"].as_array().unwrap().len(), 1);
        assert_eq!(request["tools"][0]["function"]["name"], "todo_write");
        assert!(request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("Fixture role.\n"));
        let args = json!({"todos":[{"content":"finished","status":"completed"}]});
        reply_with_tool(&mut socket, 0, "todo_write", args.clone()).await;
        let (mut socket, _) = listener.accept().await.unwrap();
        let resumed = read_request(&mut socket).await;
        assert!(resumed["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "tool"));
        reply(&mut socket, "scripted", "done", None).await;

        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert!(request["tools"].is_null());
        started.send(()).unwrap();
        proceed.await.unwrap();
        reply_with_tool(&mut socket, 1, "todo_write", args).await;
    });
    let mut fixture = Fixture::configured(&endpoint, "ask", json!({}), |config| format!(
        "default_role = \"reader\"\n{config}\n[roles.writer]\nsystem_prompt = \"Fixture role.\"\nmax_turns = 4\ntools = [\"todo_write\"]\n[roles.reader]\ntools = []\n"
    )).await;
    let opened = fixture
        .agent
        .request(
            20,
            "session/new",
            json!({
                "cwd":fixture.host, "mcpServers":[], "_meta":{PROFILE:{"roleProfile":"writer"}}
            }),
        )
        .await;
    assert!(opened["result"]["sessionId"].is_string(), "{opened}");
    fixture.session = opened["result"]["sessionId"].clone();
    let list = "_org.openeuler.xiaoo/tools/list";
    let listed = fixture
        .agent
        .request(21, list, json!({"sessionId":fixture.session}))
        .await;
    assert_eq!(
        listed["result"],
        json!({"tools":[{"name":"todo_write", "source":"builtin"}],
        "roleProfile":"writer","maxTurns":4,"discoverySources":["builtin"]})
    );
    let requested = |names: Value| json!({PROFILE:{"allowedTools":names}});
    let rpc_prompt = |session: &Value, tools| {
        json!({
            "sessionId":session, "prompt":[{"type":"text","text":"Finish a todo."}], "_meta":requested(tools)
        })
    };
    let rejected = fixture
        .agent
        .request(
            22,
            "session/prompt",
            rpc_prompt(&fixture.session, json!(["bash"])),
        )
        .await;
    assert_eq!(
        rejected["error"]["message"],
        "requested tool is outside the session allowlist"
    );
    let preview = fixture
        .agent
        .request(
            23,
            list,
            json!({"sessionId":fixture.session, "allowedTools":[]}),
        )
        .await;
    assert_eq!(preview["result"]["tools"], json!([]));
    fixture.prompt(24).await;
    assert_eq!(
        finish_fixture_prompt(&mut fixture, 24).await["result"]["stopReason"],
        "end_turn"
    );
    let saved = portable_export(&mut fixture, 25).await;
    let state = &saved["result"]["state"];
    assert!(state.get("roleProfile").is_none() && state.get("allowedTools").is_none());
    assert!(state["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| message["role"] == "tool"));
    fixture
        .agent
        .send(
            Some(26),
            "session/prompt",
            rpc_prompt(&fixture.session, json!([])),
        )
        .await;
    tokio::time::timeout(DEADLINE, pending)
        .await
        .unwrap()
        .unwrap();
    let active = fixture
        .agent
        .request(27, list, json!({"sessionId":fixture.session}))
        .await;
    assert_eq!(active["result"]["tools"], json!([]));
    release.send(()).unwrap();
    assert_eq!(
        finish_fixture_prompt(&mut fixture, 26).await["error"]["message"],
        "prompt failed"
    );
    assert_eq!(portable_export(&mut fixture, 25).await, saved);
    fixture.assert_tools(&["todo_write"]).await;

    let import = "_org.openeuler.xiaoo/session/import";
    let imported = fixture
        .agent
        .request(
            28,
            import,
            json!({
                "state":state,"cwd":fixture.host,"mcpServers":[],"roleProfile":"reader"
            }),
        )
        .await;
    let id = &imported["result"]["sessionId"];
    assert!(id.is_string(), "{imported}");
    let listed = fixture
        .agent
        .request(29, list, json!({"sessionId":id}))
        .await;
    assert_eq!(listed["result"]["tools"], json!([]));
    assert_eq!(listed["result"]["roleProfile"], "reader");
    let legacy = fixture
        .agent
        .request(
            30,
            import,
            json!({
                "state":{"backend_id":"old","llm":{},"loop_state":{},"responses_state":{}},
                "cwd":fixture.host,"mcpServers":[]
            }),
        )
        .await;
    assert_eq!(
        legacy["error"]["message"],
        "invalid or unsupported portable state"
    );
    fixture.close().await;
    model.await.unwrap();
}

#[tokio::test]
async fn elicitation_requires_a_current_valid_answer_to_resume() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let model = tokio::spawn(async move {
        for (index, phase) in [
            "accept",
            "secret",
            "decline",
            "timeout",
            "cancel",
            "invalid",
            "oversized",
        ]
        .into_iter()
        .enumerate()
        {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            assert_eq!(
                request["messages"].as_array().unwrap().last().unwrap()["content"],
                phase
            );
            let questions = match phase {
                "secret" => vec![json!({"kind":"text_input","prompt":"Enter a secret","is_secret":true})],
                "oversized" => (1..=4)
                    .map(|n| json!({"kind":"text_input","prompt":format!("{n}: {}", "\"".repeat(3_000))}))
                    .collect(),
                _ => vec![json!({"kind":"confirm","prompt":"Continue?"})],
            };
            reply_with_tool(
                &mut socket,
                index,
                "ask_user_question",
                json!({"questions":questions}),
            )
            .await;
            if phase == "accept" {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                let output = request["messages"].as_array().unwrap().last().unwrap();
                assert_eq!(output["role"], "tool");
                let answer: Value =
                    serde_json::from_str(output["content"].as_str().unwrap()).unwrap();
                assert_eq!(answer["answers"][0]["answer"], "yes");
                reply(&mut socket, "scripted", "confirmed", None).await;
            }
        }
    });
    let form_caps = json!({"elicitation":{"form":{}}});
    let mut unauthorized = Fixture::start(&endpoint, "ask", form_caps.clone()).await;
    let mode = |session: &Value| json!({"sessionId":session,"configId":"interaction","value":"interactive"});
    let select = "session/set_config_option";
    let rejected = unauthorized
        .agent
        .request(19, select, mode(&unauthorized.session))
        .await;
    assert_eq!(
        rejected["error"]["message"],
        "interactive elicitation is not authorized"
    );
    unauthorized.assert_tools(IN_MEMORY_TOOLS).await;
    unauthorized.close().await;

    let mut fixture = Fixture::configured(&endpoint, "ask", form_caps, |config| {
        config.replace(
            "exclusive_writer = true",
            "exclusive_writer = true\nallow_interaction = true\nquestion_timeout_ms = 600",
        )
    })
    .await;
    fixture.assert_tools(IN_MEMORY_TOOLS).await;
    for (index, phase) in [
        "accept",
        "secret",
        "decline",
        "timeout",
        "cancel",
        "invalid",
        "oversized",
    ]
    .into_iter()
    .enumerate()
    {
        if phase == "accept" {
            let selected = fixture
                .agent
                .request(20, select, mode(&fixture.session))
                .await;
            assert!(selected["result"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|option| {
                    option["id"] == "interaction" && option["currentValue"] == "interactive"
                }));
        }
        let id = 30 + index as u32;
        let before = portable_export(&mut fixture, 21).await;
        fixture
            .agent
            .send(
                Some(id),
                "session/prompt",
                json!({
                    "sessionId":fixture.session, "prompt":[{"type":"text","text":phase}]
                }),
            )
            .await;
        let mut question = None;
        let mut announced = None;
        let mut completed = false;
        let terminal = loop {
            let frame = fixture.agent.next().await;
            match frame["method"].as_str() {
                Some("session/update") => {
                    let update = &frame["params"]["update"];
                    if update["sessionUpdate"] == "tool_call" {
                        announced = Some(update["toolCallId"].clone());
                    }
                    completed |= update["status"] == "completed";
                }
                Some("$/cancel_request") => (),
                Some("elicitation/create") => {
                    assert!(question.is_none());
                    assert_ne!(phase, "secret");
                    let params = &frame["params"];
                    assert_eq!(params["sessionId"], fixture.session);
                    assert_eq!(params["toolCallId"], *announced.as_ref().unwrap());
                    assert_eq!(params["mode"], "form");
                    assert_eq!(
                        params["requestedSchema"]["properties"]["question_1"]["type"],
                        if phase == "oversized" {
                            "string"
                        } else {
                            "boolean"
                        }
                    );
                    question = Some(frame.clone());
                    match phase {
                        "accept" => {
                            let busy = fixture
                                .agent
                                .request(22, select, mode(&fixture.session))
                                .await;
                            assert_eq!(busy["error"]["message"], "session is busy");
                            fixture
                                .answer(
                                    &frame,
                                    json!({"action":"accept","content":{"question_1":true}}),
                                )
                                .await;
                        }
                        "oversized" => {
                            let answer = "\"".repeat(4_096);
                            fixture
                                .answer(
                                    &frame,
                                    json!({"action":"accept","content":{
                                        "question_1":answer,"question_2":answer,
                                        "question_3":answer,"question_4":answer,
                                    }}),
                                )
                                .await;
                        }
                        "decline" => fixture.answer(&frame, json!({"action":"decline"})).await,
                        "invalid" => {
                            fixture
                                .answer(
                                    &frame,
                                    json!({"action":"accept","content":{"question_1":"yes"}}),
                                )
                                .await
                        }
                        "cancel" => {
                            fixture
                                .agent
                                .send(None, "session/cancel", json!({"sessionId":fixture.session}))
                                .await
                        }
                        "timeout" => (),
                        _ => unreachable!(),
                    }
                }
                None => {
                    assert_eq!(frame["id"], id);
                    break frame;
                }
                _ => panic!("unexpected frame: {frame}"),
            }
        };
        assert_eq!(question.is_some(), phase != "secret");
        if phase == "oversized" {
            assert!(!fixture.home.join(".xiaoo/truncated_tool_output").exists());
        }
        assert_eq!(completed, phase == "accept");
        if phase == "secret" {
            assert!(announced.is_none());
        }
        match phase {
            "accept" => assert_eq!(terminal["result"]["stopReason"], "end_turn"),
            "cancel" => assert_eq!(terminal["result"]["stopReason"], "cancelled"),
            _ => assert_eq!(terminal["error"]["message"], "interaction_required"),
        }
        if phase == "timeout" {
            fixture
                .answer(
                    &question.unwrap(),
                    json!({"action":"accept","content":{"question_1":true}}),
                )
                .await;
        }
        if phase != "accept" {
            assert_eq!(portable_export(&mut fixture, 21).await, before);
        }
    }
    model.await.unwrap();
    fixture.close().await;
}

#[tokio::test]
async fn model_and_reasoning_are_frozen_per_turn_and_import_resets_reasoning() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let (started, pending) = oneshot::channel();
    let (release, proceed) = oneshot::channel();
    let model = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert_eq!(request["model"], "scripted");
        assert!(request.get("reasoning_effort").is_none());
        reply(&mut socket, "scripted", "original", None).await;

        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert_eq!(request["model"], "switched");
        assert_eq!(request["reasoning_effort"], "xhigh");
        started.send(()).unwrap();
        proceed.await.unwrap();
        reply(&mut socket, "switched", "changed", None).await;

        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert_eq!(request["model"], "switched");
        assert_eq!(request["reasoning_effort"], "high");
        assert!(request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| { message["role"] == "assistant" && message["content"] == "changed" }));
        socket
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });

    let mut fixture = Fixture::configured(&endpoint, "ask", json!({}), |config| {
        config.replace(
            "[models.other]\nprovider = \"openai\"\nmodel = \"scripted\"",
            "[models.other]\nprovider = \"openai\"\nmodel = \"switched\"\nreasoning_efforts = [\"high\", \"max\"]\ndefault_reasoning = \"high\""
        ).replace("ACP_TEST_OTHER_KEY", "ACP_TEST_KEY")
    }).await;
    fixture.prompt(40).await;
    let reply = finish_fixture_prompt(&mut fixture, 40).await;
    let turn = "org.openeuler.xiaoo/turn";
    assert_eq!(
        reply["result"]["_meta"][turn],
        json!({"modelProfile":"mock","reasoning":"default"})
    );

    let select = "session/set_config_option";
    let option = |session: &Value, id: &str, value: &str| {
        json!({
            "sessionId":session,"configId":id,"value":value
        })
    };
    let switched = fixture
        .agent
        .request(41, select, option(&fixture.session, "model", "other"))
        .await;
    assert_eq!(
        switched["result"]["configOptions"][1]["currentValue"],
        "high"
    );
    let invalid = fixture
        .agent
        .request(42, select, option(&fixture.session, "reasoning", "off"))
        .await;
    assert_eq!(
        invalid["error"]["message"],
        "reasoning option is unavailable for this model"
    );
    let selected = fixture
        .agent
        .request(43, select, option(&fixture.session, "reasoning", "max"))
        .await;
    assert_eq!(
        selected["result"]["configOptions"][1]["currentValue"],
        "max"
    );
    fixture.prompt(44).await;
    tokio::time::timeout(DEADLINE, pending)
        .await
        .unwrap()
        .unwrap();
    for (id, value) in [("model", "mock"), ("reasoning", "high")] {
        let busy = fixture
            .agent
            .request(45, select, option(&fixture.session, id, value))
            .await;
        assert_eq!(busy["error"]["message"], "session is busy");
    }
    release.send(()).unwrap();
    let reply = finish_fixture_prompt(&mut fixture, 44).await;
    assert_eq!(
        reply["result"]["_meta"][turn],
        json!({"modelProfile":"other","reasoning":"max"})
    );
    let export = portable_export(&mut fixture, 46).await;
    let state = &export["result"]["state"];
    assert_eq!(state["modelProfile"], "other");
    assert!(state.get("reasoning").is_none());

    let imported = fixture
        .agent
        .request(
            47,
            "_org.openeuler.xiaoo/session/import",
            json!({
                "cwd":fixture.host,"mcpServers":[],"state":state
            }),
        )
        .await;
    assert_eq!(
        imported["result"]["configOptions"][1]["currentValue"],
        "high"
    );
    fixture.session = imported["result"]["sessionId"].clone();
    fixture.prompt(48).await;
    let failed = finish_fixture_prompt(&mut fixture, 48).await;
    assert_eq!(failed["error"]["message"], "prompt failed");
    assert_eq!(
        failed["error"]["data"]["turn"],
        json!({"modelProfile":"other","reasoning":"high"})
    );
    fixture.close().await;
    model.await.unwrap();
}

#[path = "http_mcp_test.rs"]
mod http_mcp;
