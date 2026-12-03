use std::{path::Path, process::Stdio, time::Duration};

use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::oneshot,
};

#[path = "delegation_test.rs"]
mod delegation;

#[path = "../../loopback_env.rs"]
mod loopback_env;

#[path = "provider_stops_test.rs"]
mod provider_stops;

const DEADLINE: Duration = Duration::from_secs(15);
const NUMERIC_TEST_BEARER: u64 = 743_861_520_947;
const PROFILE: &str = "org.openeuler.xiaoo/acp";
const USAGE: &str = "org.openeuler.xiaoo/usage";

struct Agent {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Agent {
    async fn send(&mut self, id: Option<u32>, method: &str, params: Value) {
        let mut message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if let Some(id) = id {
            message["id"] = json!(id);
        }
        let mut bytes = serde_json::to_vec(&message).unwrap();
        bytes.push(b'\n');
        self.input.write_all(&bytes).await.unwrap();
    }

    async fn next(&mut self) -> Value {
        let mut line = String::new();
        let bytes = tokio::time::timeout(DEADLINE, self.output.read_line(&mut line))
            .await
            .expect("ACP message deadline")
            .unwrap();
        assert_ne!(bytes, 0, "unexpected ACP EOF");
        assert!(!line.contains("isolated-test-token"));
        assert!(!line.contains("separate-fixture-credential"));
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("non-ACP stdout: {line:?}"))
    }

    async fn response(&mut self, id: u32) -> (Value, String) {
        let (response, text, _) = self.response_with_updates(id).await;
        (response, text)
    }

    async fn response_with_updates(&mut self, id: u32) -> (Value, String, String) {
        let mut text = String::new();
        let mut reasoning = String::new();
        loop {
            let message = self.next().await;
            if let Some(method) = message["method"].as_str() {
                assert_eq!(
                    method, "session/update",
                    "unexpected client callback {message}"
                );
                let update = &message["params"]["update"];
                assert!(matches!(
                    update["sessionUpdate"].as_str(),
                    Some("agent_message_chunk" | "agent_thought_chunk")
                ));
                let delta = update["content"]["text"].as_str().unwrap();
                if update["sessionUpdate"] == "agent_message_chunk" {
                    text.push_str(delta);
                } else {
                    reasoning.push_str(delta);
                }
            } else {
                assert_eq!(message["id"], id);
                return (message, text, reasoning);
            }
        }
    }

    async fn request(&mut self, id: u32, method: &str, params: Value) -> Value {
        self.send(Some(id), method, params).await;
        self.response(id).await.0
    }
}

async fn read_request(socket: &mut TcpStream) -> Value {
    read_request_with_path(socket).await.1
}

async fn read_request_with_path(socket: &mut TcpStream) -> (String, Value) {
    read_authenticated_request(socket, "authorization", "Bearer isolated-test-token").await
}

async fn read_authenticated_request(
    socket: &mut TcpStream,
    header: &str,
    credential: &str,
) -> (String, Value) {
    let mut reader = BufReader::new(socket);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await.unwrap();
    let path = request_line.split_whitespace().nth(1).unwrap().to_owned();
    let mut size = None;
    let mut authorization = None;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.trim().split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                size = Some(value.trim().parse::<usize>().unwrap());
            }
            if name.eq_ignore_ascii_case(header) {
                authorization = Some(value.trim().to_string());
            }
        }
    }
    assert_eq!(authorization.as_deref(), Some(credential));
    let mut body = vec![0; size.expect("HTTP request length")];
    reader.read_exact(&mut body).await.unwrap();
    (path, serde_json::from_slice(&body).unwrap())
}

async fn receive_request(socket: &mut TcpStream) -> Value {
    let request = read_request(socket).await;
    assert!(
        request["tools"].is_null() || request["tools"] == json!([]),
        "{request}"
    );
    request
}

async fn reply(socket: &mut TcpStream, model: &str, text: &str, usage: Option<Value>) {
    let mut chunk = json!({
        "id":"test", "object":"chat.completion.chunk", "created":0, "model":model,
        "choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]
    });
    if let Some(usage) = usage {
        chunk["usage"] = usage;
    }
    send_sse(socket, format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
}

async fn send_sse(socket: &mut TcpStream, body: String) {
    socket.write_all(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    ).as_bytes()).await.unwrap();
}

fn profile(id: &str, model: &str, endpoint: &str, key: &str) -> String {
    format!("[models.{id}]\nprovider = \"openai\"\nmodel = \"{model}\"\napi_base = \"{endpoint}\"\napi_key_env = \"{key}\"\n")
}

fn contents(path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut entries = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                std::fs::read(entry.path()).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

fn spawn_agent(config: &Path, cwd: &Path, home: &Path) -> Agent {
    spawn_agent_with_streaming(config, cwd, home, true)
}

fn spawn_agent_with_streaming(config: &Path, cwd: &Path, home: &Path, streaming: bool) -> Agent {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xiaoo"));
    command
        .args(["acp", "--config"])
        .arg(config)
        .current_dir(cwd)
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XIAOO_CONFIG", home.join("unexpected-default-config.toml"))
        .env("ACP_TEST_KEY", "isolated-test-token")
        .env("ACP_TEST_OTHER_KEY", "separate-fixture-credential")
        .env("ACP_TEST_NUMERIC_KEY", NUMERIC_TEST_BEARER.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if !streaming {
        command.env("XIAOO_NON_STREAMING", "1");
    }
    let mut child = command.spawn().unwrap();
    Agent {
        input: child.stdin.take().unwrap(),
        output: BufReader::new(child.stdout.take().unwrap()),
        child,
    }
}

#[tokio::test]
async fn controlled_text_session_over_stdio() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let cwd = root.path().join("process-cwd");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("keep"), b"untouched").unwrap();
    std::fs::write(home.join("keep"), b"untouched").unwrap();
    let home_before = contents(&home);
    let cwd_before = contents(&cwd);
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        provider.local_addr().unwrap()
    );
    let config = root.path().join("agent.toml");
    std::fs::write(
        &config,
        format!(
            "default_model = \"first\"\n{}{}max_tokens = 3072\n{}",
            profile("first", "one", &endpoint, "ACP_TEST_KEY"),
            profile("second", "two", &endpoint, "ACP_TEST_KEY"),
            profile("unavailable", "no-secret", &endpoint, "ACP_MISSING_KEY"),
        ),
    )
    .unwrap();

    let mut agent = spawn_agent(&config, &cwd, &home);
    let setup = json!({"cwd":"/client-workspace", "mcpServers":[]});
    let pre_init = agent.request(1, "session/new", setup.clone()).await;
    assert_eq!(pre_init["error"]["code"], -32600);
    let handshake = agent
        .request(
            2,
            "initialize",
            json!({
                "protocolVersion": 2,
                "info": {"name":"test-client", "version":"1.0.0"},
                "capabilities": {}
            }),
        )
        .await;
    assert!(handshake.get("error").is_none(), "{handshake}");
    let handshake = &handshake["result"];
    assert_eq!(handshake["protocolVersion"], 1);
    assert_eq!(handshake["agentInfo"]["name"], "xiaoo");
    let binary = env!("CARGO_BIN_EXE_xiaoo");
    let version = Command::new(binary)
        .arg("--version")
        .output()
        .await
        .unwrap();
    assert!(version.status.success());
    let version = std::str::from_utf8(&version.stdout).unwrap().trim();
    let verbose = Command::new(binary)
        .args(["--version", "--verbose"])
        .output()
        .await
        .unwrap();
    assert!(verbose.status.success());
    let verbose = std::str::from_utf8(&verbose.stdout).unwrap().trim();
    for (args, expected) in [
        (&["acp", "--version"][..], version),
        (&["acp", "--version", "--verbose"][..], verbose),
    ] {
        let acp = Command::new(binary).args(args).output().await.unwrap();
        assert!(acp.status.success());
        assert_eq!(std::str::from_utf8(&acp.stdout).unwrap().trim(), expected);
    }

    assert_eq!(handshake["agentInfo"]["version"], version);
    let commit = handshake["_meta"]["org.openeuler.xiaoo/build"]["commit"]
        .as_str()
        .unwrap();
    assert_eq!(verbose, format!("xiaoo {version} (commit {commit})"));
    assert_eq!(
        handshake["agentCapabilities"]["_meta"][PROFILE]["mode"],
        "controlled-text"
    );
    assert_eq!(handshake["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        handshake["agentCapabilities"]["_meta"][PROFILE]["state"]["readVersions"],
        json!([1, 2])
    );
    assert_ne!(
        handshake["agentCapabilities"]["mcpCapabilities"]["http"],
        true
    );
    assert_ne!(
        handshake["agentCapabilities"]["mcpCapabilities"]["sse"],
        true
    );

    let mcp = agent
        .request(
            3,
            "session/new",
            json!({
                "cwd":"/client-workspace",
                "mcpServers":[{"name":"stdio", "command":"/bin/false", "args":[], "env":[]}]
            }),
        )
        .await;
    assert_eq!(
        mcp["error"]["message"],
        "the controlled profile requires empty mcpServers"
    );
    let missing = agent.request(4, "session/new", json!({
        "cwd":"/client-workspace", "mcpServers":[], "_meta":{PROFILE:{"modelProfile":"unavailable"}}
    })).await;
    assert_eq!(missing["error"]["code"], -32000);

    let first = agent.request(5, "session/new", setup.clone()).await;
    let first = first["result"]["sessionId"].as_str().unwrap();
    let second = agent.request(6, "session/new", json!({
        "cwd":"/client-workspace", "mcpServers":[], "_meta":{PROFILE:{"modelProfile":"second"}}
    })).await;
    let second = second["result"]["sessionId"].as_str().unwrap();
    assert_ne!(first, second);
    let (in_flight, wait_for_request) = oneshot::channel();
    let provider = tokio::spawn(async move {
        let (mut socket, _) = provider.accept().await.unwrap();
        let request = receive_request(&mut socket).await;
        assert_eq!(request["model"], "one");
        assert!(request.get("max_tokens").is_none());
        assert!(request["messages"]
            .to_string()
            .contains("file:///client-workspace/missing"));
        reply(
            &mut socket,
            "one",
            "first reply",
            Some(json!({
                "prompt_tokens":9, "completion_tokens":4, "total_tokens":13
            })),
        )
        .await;
        drop(socket);

        let (mut socket, _) = provider.accept().await.unwrap();
        let request = receive_request(&mut socket).await;
        assert_eq!(request["model"], "two");
        assert_eq!(request["max_tokens"], 3072);
        assert!(!request["messages"].to_string().contains("first reply"));
        in_flight.send(()).unwrap();
        let pending = tokio::spawn(async move {
            let mut buf = [0];
            socket.read(&mut buf).await
        });

        let (mut socket, _) = provider.accept().await.unwrap();
        let request = receive_request(&mut socket).await;
        assert_eq!(request["model"], "two");
        assert_eq!(request["max_tokens"], 3072);
        assert!(request["messages"].to_string().contains("first reply"));
        reply(&mut socket, "two", "after switch", None).await;
        pending.abort();
    });

    agent.send(Some(7), "session/prompt", json!({"sessionId":first,"prompt":[
        {"type":"text","text":"hello"},
        {"type":"resource_link","name":"workspace reference","uri":"file:///client-workspace/missing"}
    ]})).await;
    let (reply, text) = agent.response(7).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    assert_eq!(text, "first reply");
    assert_eq!(
        reply["result"]["_meta"][USAGE],
        json!({
            "version":1,"inputTokens":9,"outputTokens":4,"status":"complete"
        })
    );

    agent
        .send(
            Some(8),
            "session/prompt",
            json!({"sessionId":second,"prompt":[
                {"type":"text","text":"wait for cancellation"}
            ]}),
        )
        .await;
    tokio::time::timeout(DEADLINE, wait_for_request)
        .await
        .expect("the provider received the prompt before cancellation")
        .unwrap();
    agent
        .send(None, "session/cancel", json!({"sessionId":second}))
        .await;
    let (cancelled, _) = tokio::time::timeout(Duration::from_secs(5), agent.response(8))
        .await
        .expect("cancelled prompt settles within its cleanup deadline");
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );

    let selected = agent
        .request(
            9,
            "session/set_config_option",
            json!({
                "sessionId":first,"configId":"model","value":"second"
            }),
        )
        .await;
    assert_eq!(
        selected["result"]["configOptions"][0]["currentValue"],
        "second"
    );
    agent
        .send(
            Some(10),
            "session/prompt",
            json!({"sessionId":first,"prompt":[
                {"type":"text","text":"continue"}
            ]}),
        )
        .await;
    let (reply, text) = agent.response(10).await;
    assert_eq!(text, "after switch");
    assert_eq!(
        reply["result"]["_meta"][USAGE],
        json!({
            "version":1,"inputTokens":null,"outputTokens":null,"status":"unavailable"
        })
    );
    let failed = agent
        .request(
            11,
            "session/prompt",
            json!({"sessionId":first,"prompt":[
                {"type":"image","data":"","mimeType":"image/png"}
            ]}),
        )
        .await;
    assert_eq!(failed["error"]["code"], -32602);
    assert_eq!(
        agent
            .request(12, "session/close", json!({"sessionId": first}))
            .await["result"],
        json!({})
    );

    drop(agent.input);
    let status = tokio::time::timeout(DEADLINE, agent.child.wait())
        .await
        .unwrap()
        .unwrap();
    let mut stderr = String::new();
    agent
        .child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .await
        .unwrap();
    assert!(status.success(), "{stderr}");
    let mut trailing_stdout = Vec::new();
    agent
        .output
        .read_to_end(&mut trailing_stdout)
        .await
        .unwrap();
    assert!(
        trailing_stdout.is_empty(),
        "unexpected stdout after ACP close"
    );

    assert!(!stderr.contains("isolated-test-token"));
    provider.await.unwrap();
    assert_eq!(contents(&cwd), cwd_before);
    assert_eq!(contents(&home), home_before);
}

async fn start_text_fixture(provider: &TcpListener, root: &Path) -> (Agent, String) {
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        provider.local_addr().unwrap()
    );
    let model = profile("test", "test-model", &endpoint, "ACP_TEST_KEY");
    start_configured_fixture(root, format!("{model}context_window = 4096\n"), true).await
}

async fn start_configured_fixture(
    root: &Path,
    settings: String,
    streaming: bool,
) -> (Agent, String) {
    let config = root.join("acp.toml");
    std::fs::write(&config, format!("default_model = \"test\"\n{settings}")).unwrap();
    let mut agent = spawn_agent_with_streaming(&config, root, root, streaming);
    assert_eq!(
        agent
            .request(1, "initialize", json!({"protocolVersion": 1}))
            .await["result"]["protocolVersion"],
        1
    );
    let opened = agent
        .request(2, "session/new", json!({"cwd":"/client","mcpServers":[]}))
        .await;
    let id = opened["result"]["sessionId"]
        .as_str()
        .expect("session ID")
        .to_owned();
    (agent, id)
}

#[tokio::test]
async fn close_cancels_in_flight_compaction_before_releasing_session() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut agent, session) = start_text_fixture(&listener, root.path()).await;
    let (compacting, wait_for_compaction) = oneshot::channel();

    let provider = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = receive_request(&mut socket).await;
            assert_eq!(request["stream"], true);
            reply(&mut socket, "test-model", "reply", None).await;
        }

        let (mut socket, _) = listener.accept().await.unwrap();
        let request = receive_request(&mut socket).await;
        assert_ne!(request["stream"], true);
        assert!(request["messages"]
            .to_string()
            .contains("covered_message_count"));
        compacting.send(()).unwrap();
        // The compaction request remains blocked until the Agent drops it.
        let mut buf = [0];
        assert_eq!(socket.read(&mut buf).await.unwrap(), 0);
    });

    for call in 3..6 {
        let reply = agent
            .request(
                call,
                "session/prompt",
                json!({"sessionId":session,"prompt":[{"type":"text","text":"seed history"}]}),
            )
            .await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    }

    agent
        .send(
            Some(6),
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"context token ".repeat(1200)}]}),
        )
        .await;
    tokio::time::timeout(DEADLINE, wait_for_compaction)
        .await
        .unwrap()
        .unwrap();
    agent
        .send(Some(7), "session/close", json!({"sessionId":session}))
        .await;

    tokio::time::timeout(Duration::from_secs(4), async {
        assert_eq!(
            agent.response(6).await.0["result"]["stopReason"],
            "cancelled"
        );
        assert_eq!(agent.response(7).await.0["result"], json!({}));
        provider.await.unwrap();
    })
    .await
    .expect("close must cancel the active compaction before returning success");
}

#[tokio::test]
async fn stream_failure_reports_the_published_boundary() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut agent, session) = start_text_fixture(&listener, root.path()).await;
    let (fail_first, wait_for_publication) = oneshot::channel();
    let prefix = "the first reply has already been published";
    let provider = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        receive_request(&mut socket).await;
        let chunk = json!({
            "id":"first","object":"chat.completion.chunk","created":0,"model":"test-model",
            "choices":[{"index":0,"delta":{"content":prefix}}]
        });
        let body = format!("data: {chunk}\n\n");
        socket.write_all(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n",
            body.len()
        ).as_bytes()).await.unwrap();
        wait_for_publication.await.unwrap();
        // End the first attempt without the HTTP chunk terminator.
        drop(socket);
        listener
    });

    agent
        .send(
            Some(3),
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"reply once"}]}),
        )
        .await;
    let update = agent.next().await;
    assert_eq!(update["method"], "session/update");
    assert_eq!(update["params"]["update"]["content"]["text"], prefix);
    fail_first.send(()).unwrap();

    let (response, remaining_text) = agent.response(3).await;
    assert_eq!(
        response["error"]["message"],
        format!(
            "prompt delivery interrupted after publishing {} text bytes and 0 reasoning bytes",
            prefix.len()
        ),
        "{response}"
    );
    assert!(remaining_text.is_empty());
    let listener = provider.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn truncated_stream_reports_max_tokens() {
    assert_truncated_response(true, true).await;
}

#[tokio::test]
async fn truncated_completion_reports_max_tokens() {
    assert_truncated_response(false, true).await;
}

#[tokio::test]
async fn truncated_stream_without_content_preserves_usage_and_export() {
    assert_truncated_response(true, false).await;
}

async fn assert_truncated_response(streaming: bool, has_content: bool) {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let config = root.path().join("acp.toml");
    std::fs::write(
        &config,
        format!(
            "default_model = \"test\"\ndefault_role = \"test\"\n{}max_tokens = 32768\n[roles.test]\ntools = [\"todo_write\"]\n[delegation]\npermission = \"preauthorized\"\n",
            profile("test", "test-model", &endpoint, "ACP_TEST_KEY"),
        ),
    )
    .unwrap();
    let mut agent = spawn_agent_with_streaming(&config, root.path(), root.path(), streaming);
    agent
        .request(1, "initialize", json!({"protocolVersion": 1}))
        .await;
    let opened = agent
        .request(2, "session/new", json!({"cwd":"/client","mcpServers":[]}))
        .await;
    let session = opened["result"]["sessionId"].as_str().expect("session ID");
    let text = "The provider stopped partway through its answer.";
    let provider = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert_eq!(request["stream"].as_bool().unwrap_or(false), streaming);
        assert_eq!(request["max_tokens"], 32768);
        assert!(
            request["tools"].to_string().contains("todo_write"),
            "{request}"
        );
        let mut message = json!({
            "role": "assistant",
            "content": text,
            "tool_calls": [
                {"index": 0, "id": "complete", "type": "function", "function": {
                    "name": "todo_write",
                    "arguments": "{\"todos\":[{\"content\":\"must never run\",\"status\":\"completed\"}]}"
                }},
                {"index": 1, "id": "partial", "type": "function", "function": {
                    "name": "todo_write", "arguments": "{\"todos\":["
                }}
            ]
        });
        if !has_content {
            message = json!({"role": "assistant"});
        }
        let choice = if streaming { "delta" } else { "message" };
        let body = json!({
            "id":"test", "object":if streaming { "chat.completion.chunk" } else { "chat.completion" },
            "created":0, "model":"test-model",
            "choices":[{"index":0, (choice):message, "finish_reason":"length"}],
            "usage":{"prompt_tokens":5,"completion_tokens":9,"total_tokens":14}
        });
        if streaming {
            send_sse(&mut socket, format!("data: {body}\n\ndata: [DONE]\n\n")).await;
        } else {
            let response = body.to_string();
            socket.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            ).as_bytes()).await.unwrap();
        }
    });
    agent
        .send(
            Some(3),
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"reply once"}]}),
        )
        .await;
    let (response, published) = agent.response(3).await;
    assert_eq!(response["result"]["stopReason"], "max_tokens", "{response}");
    assert_eq!(
        response["result"]["_meta"][USAGE],
        json!({"version":1,"inputTokens":5,"outputTokens":9,"status":"complete"})
    );
    assert_eq!(published, if has_content { text } else { "" });
    let saved = agent
        .request(
            4,
            "_org.openeuler.xiaoo/session/export",
            json!({"sessionId":session}),
        )
        .await;
    let messages = saved["result"]["state"]["messages"]
        .as_array()
        .expect("exported messages");
    assert_eq!(messages.len(), if has_content { 2 } else { 1 });
    assert_eq!(
        messages
            .iter()
            .any(|message| message.to_string().contains(text)),
        has_content
    );
    assert!(
        !saved["result"].to_string().contains("must never run"),
        "{saved}"
    );
    provider.await.unwrap();
}

#[tokio::test]
async fn conflicting_output_reserve_is_rejected_on_open_and_switch() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("acp.toml");
    let endpoint = "http://127.0.0.1:1/v1/chat/completions";
    std::fs::write(
        &config,
        format!(
            "default_model = \"ok\"\n{}{}context_window = 4096\nreserved_for_output = 3583\n",
            profile("ok", "good-model", endpoint, "ACP_TEST_KEY"),
            profile("bad", "bad-model", endpoint, "ACP_TEST_KEY"),
        ),
    )
    .unwrap();
    let mut agent = spawn_agent(&config, root.path(), root.path());
    agent
        .request(1, "initialize", json!({"protocolVersion": 1}))
        .await;
    let rejected = agent
        .request(
            2,
            "session/new",
            json!({"cwd":"/client","mcpServers":[],"_meta":{(PROFILE):{"modelProfile":"bad"}}}),
        )
        .await;
    let accepted = agent
        .request(3, "session/new", json!({"cwd":"/client","mcpServers":[]}))
        .await;
    let session = accepted["result"]["sessionId"]
        .as_str()
        .expect("session ID");
    let switch = agent
        .request(
            4,
            "session/set_config_option",
            json!({"sessionId":session,"configId":"model","value":"bad"}),
        )
        .await;
    for response in [rejected, switch] {
        assert_eq!(response["error"]["code"], -32602, "{response}");
        assert_eq!(
            response["error"]["message"],
            "model profile \"bad\": context_window 4096 leaves no input history budget with reserved_for_output 3583 and system reserve 512"
        );
    }
    let saved = agent
        .request(
            5,
            "_org.openeuler.xiaoo/session/export",
            json!({"sessionId":session}),
        )
        .await;
    assert_eq!(saved["result"]["state"]["modelProfile"], "ok", "{saved}");
}

#[tokio::test]
async fn slow_client_receives_a_burst_in_order_before_prompt_completion() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut agent, session) = start_text_fixture(&listener, root.path()).await;
    let (sent, burst_sent) = oneshot::channel();
    // Each delta is large enough to emit immediately. The burst exceeds both
    // the notification queue and the stdout pipe while the client pauses reads.
    let text = "visible answer ".repeat(8);
    let thought = "provider reasoning ".repeat(8);
    let provider_text = text.clone();
    let provider_thought = thought.clone();
    let chunks = 512;
    let provider = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        receive_request(&mut socket).await;
        let mut body = String::new();
        for index in 0..chunks {
            let chunk = json!({
                "id":"burst","object":"chat.completion.chunk","created":0,"model":"test-model",
                "choices":[{"index":0,"delta":{
                    "content":format!("{index}:{provider_text}"),
                    "reasoning_content":format!("{index}:{provider_thought}")
                }}]
            });
            body.push_str(&format!("data: {chunk}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        send_sse(&mut socket, body).await;
        sent.send(()).unwrap();
    });
    agent
        .send(
            Some(3),
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"reply once"}]}),
        )
        .await;
    tokio::time::timeout(DEADLINE, burst_sent)
        .await
        .unwrap()
        .unwrap();

    for index in 0..chunks {
        for (kind, delta) in [
            ("agent_thought_chunk", &thought),
            ("agent_message_chunk", &text),
        ] {
            let update = agent.next().await;
            assert_eq!(update["method"], "session/update", "{update}");
            let update = &update["params"]["update"];
            assert_eq!(update["sessionUpdate"], kind, "{update}");
            assert_eq!(update["content"]["text"], format!("{index}:{delta}"));
        }
    }
    let result = agent.next().await;
    assert_eq!(result["id"], 3);
    assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
    assert_eq!(
        agent
            .request(4, "session/close", json!({"sessionId":session}))
            .await["result"],
        json!({})
    );
    provider.await.unwrap();
}

#[tokio::test]
async fn portable_history_uses_the_state_budget_unless_explicitly_configured() {
    const KIB: usize = 1024;
    let recent = "r".repeat(384 * KIB);
    let generated = "g".repeat(256 * KIB);
    let seed = json!({
        "format": "xiaoo-acp-conversation",
        "version": 1,
        "modelProfile": "mock",
        "messages": [],
        "plan": [],
        "history": [
            {"type": "assistant", "text": "o".repeat(256 * KIB)},
            {"type": "tool_call", "id": "lookup", "title": "Read", "kind": "read"},
            {"type": "assistant", "text": "m".repeat(1280 * KIB)},
            {"type": "tool_status", "id": "lookup", "status": "completed"},
            {"type": "assistant", "text": recent},
        ],
    });
    let seed_bytes = serde_json::to_vec(&seed).unwrap().len();
    assert!(seed_bytes < 2 * 1024 * KIB);
    assert!(seed_bytes + generated.len() > 2 * 1024 * KIB);

    for limits in [
        "",
        "[limits]\nhistory_max_bytes = 4194304\nhistory_max_events = 8\n",
    ] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("workspace");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&cwd).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let config = root.path().join("agent.toml");
        std::fs::write(
            &config,
            format!(
                "default_model = \"mock\"\n{limits}{}",
                profile("mock", "test", &endpoint, "ACP_TEST_KEY")
            ),
        )
        .unwrap();
        let model = tokio::spawn({
            let generated = generated.clone();
            async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                receive_request(&mut socket).await;
                reply(&mut socket, "test", &generated, None).await;
            }
        });

        let mut agent = spawn_agent(&config, &cwd, &home);
        let initialized = agent
            .request(
                1,
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": {}}),
            )
            .await;
        assert!(initialized.get("result").is_some());
        let request = |state: &Value| json!({"cwd": cwd, "mcpServers": [], "state": state});
        let imported = agent
            .request(2, "_org.openeuler.xiaoo/session/import", request(&seed))
            .await;
        let id = imported["result"]["sessionId"]
            .as_str()
            .expect("imported seed");
        agent
            .send(
                Some(3),
                "session/prompt",
                json!({"sessionId": id, "prompt": [{"type": "text", "text": "continue"}]}),
            )
            .await;
        let (result, text) = agent.response(3).await;
        assert_eq!(result["result"]["stopReason"], "end_turn");
        assert_eq!(text, generated);
        model.await.unwrap();

        let exported = agent
            .request(
                4,
                "_org.openeuler.xiaoo/session/export",
                json!({"sessionId": id}),
            )
            .await;
        if limits.is_empty() {
            let state = exported.pointer("/result/state").expect("portable export");
            assert!(serde_json::to_vec(state).unwrap().len() <= 2 * 1024 * KIB);
            assert_eq!(
                state["history"],
                json!([
                    {"type": "assistant", "text": recent},
                    {"type": "user", "text": "continue"},
                    {"type": "assistant", "text": generated},
                ])
            );
            let restored = agent
                .request(5, "_org.openeuler.xiaoo/session/import", request(state))
                .await;
            let restored_id = restored["result"]["sessionId"]
                .as_str()
                .expect("imported export");
            let round_trip = agent
                .request(
                    6,
                    "_org.openeuler.xiaoo/session/export",
                    json!({"sessionId": restored_id}),
                )
                .await;
            assert_eq!(round_trip.pointer("/result/state"), Some(state));
        } else {
            assert_eq!(
                exported["error"]["message"],
                "conversation exceeds portable state limits"
            );
        }
    }
}
