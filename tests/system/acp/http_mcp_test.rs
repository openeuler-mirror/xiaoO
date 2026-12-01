use super::*;
use std::collections::HashMap;

async fn request(socket: &mut TcpStream) -> (String, String, HashMap<String, String>, Value) {
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap().to_owned();
    let path = parts.next().unwrap().to_owned();
    let mut headers = HashMap::new();
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.trim().split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let length = headers
        .get("content-length")
        .map(|n| n.parse().unwrap())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    (method, path, headers, body)
}

async fn reply_http(socket: &mut TcpStream, status: &str, headers: &str, body: &str) {
    socket
        .write_all(
            format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
            .as_bytes(),
        )
        .await
        .unwrap();
}

fn http_server(name: &str, url: &str) -> Value {
    json!({"type":"http","name":name,"url":url,"headers":[]})
}

#[tokio::test]
async fn http_mcp_validates_every_binding_before_connecting_and_rejects_redirects() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/mcp", server.local_addr().unwrap());
    let target = format!("http://{}/capture", redirect_target.local_addr().unwrap());
    let mut fixture = Fixture::configured(
        "http://127.0.0.1:1/v1/chat/completions",
        "ask",
        json!({}),
        |cfg| format!("{cfg}\n[mcp_servers.approved]\nurl = \"{base}\"\ntools = [\"ping\"]\n"),
    )
    .await;
    let approved = http_server("approved", &base);
    let mut host_override = approved.clone();
    host_override["headers"] = json!([{"name":"Host","value":"another-host"}]);
    let mut credential_override = approved.clone();
    credential_override["_meta"] = json!({"bearer_token_env":"OTHER_KEY"});
    for denied in [
        json!({"name":"approved","command":"true","args":[],"env":[]}),
        json!({"type":"stdio","name":"approved","command":"true","args":[],"env":[]}),
        json!({"type":"sse","name":"approved","url":base,"headers":[]}),
        http_server("unknown", &base),
        http_server("approved", &target),
        http_server("approved", &format!("{base}?route=another")),
        http_server("approved", &format!("{base}#fragment")),
        http_server("approved", &base.replacen("://", "://user@", 1)),
        host_override,
        credential_override,
        approved.clone(),
    ] {
        let rejected = fixture
            .agent
            .request(
                20,
                "session/new",
                json!({
                    "cwd":fixture.host,"mcpServers":[approved,denied]
                }),
            )
            .await;
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), server.accept())
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), redirect_target.accept())
            .await
            .is_err()
    );

    let relay = tokio::spawn(async move {
        let (mut socket, _) = server.accept().await.unwrap();
        let (method, path, _, _) = request(&mut socket).await;
        assert_eq!((method.as_str(), path.as_str()), ("POST", "/mcp"));
        reply_http(
            &mut socket,
            "307 Temporary Redirect",
            &format!("Location: {target}\r\n"),
            "",
        )
        .await;
    });
    let rejected = fixture
        .agent
        .request(
            21,
            "session/new",
            json!({
                "cwd":fixture.host,"mcpServers":[approved]
            }),
        )
        .await;
    assert_eq!(
        rejected["error"]["message"],
        "approved MCP servers could not be initialized"
    );
    relay.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), redirect_target.accept())
            .await
            .is_err()
    );
    fixture.close().await;
}

#[tokio::test]
async fn http_mcp_executes_only_approved_tools_and_fences_uncertain_calls() {
    let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", peer.local_addr().unwrap());
    let (call_pending, pending) = oneshot::channel();
    let mcp = tokio::spawn(async move {
        let mut sessions = 0;
        let mut closed = 0;
        let mut active = None;
        let mut call_pending = Some(call_pending);
        let mut held = None;
        loop {
            let (mut socket, _) = peer.accept().await.unwrap();
            let (method, path, headers, body) = request(&mut socket).await;
            assert_eq!(path, "/mcp");
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some("Bearer isolated-test-token")
            );
            if method == "DELETE" {
                assert_eq!(headers.get("mcp-session-id"), active.as_ref());
                let status = if closed == 0 {
                    "202 Accepted"
                } else {
                    "500 Internal Server Error"
                };
                reply_http(&mut socket, status, "", "").await;
                active = None;
                closed += 1;
                if closed == 2 {
                    break;
                }
                continue;
            }
            let mut response_headers = "Content-Type: application/json\r\n".to_owned();
            let result = match body["method"].as_str().unwrap() {
                "initialize" => {
                    assert!(active.is_none());
                    sessions += 1;
                    let id = format!("mcp-session-{sessions}");
                    response_headers.push_str(&format!("Mcp-Session-Id: {id}\r\n"));
                    active = Some(id);
                    json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                        "serverInfo":{"name":"fixture","version":"1"}})
                }
                "notifications/initialized" | "notifications/cancelled" => {
                    assert_eq!(headers.get("mcp-session-id"), active.as_ref());
                    reply_http(&mut socket, "202 Accepted", "", "").await;
                    continue;
                }
                "tools/list" => {
                    assert_eq!(headers.get("mcp-session-id"), active.as_ref());
                    json!({"tools":[
                        {"name":"ping","description":"returns a confirmation","inputSchema":{"type":"object"}},
                        {"name":"blocked","description":"must stay unavailable","inputSchema":{"type":"object"}}
                    ]})
                }
                "tools/call" => {
                    assert_eq!(headers.get("mcp-session-id"), active.as_ref());
                    assert_eq!(body["params"]["name"], "ping");
                    assert_eq!(body["params"]["arguments"], json!({"value":"probe"}));
                    if sessions == 2 {
                        assert!(held.is_none(), "MCP tool was retried");
                        held = Some(socket);
                        call_pending.take().unwrap().send(()).unwrap();
                        continue;
                    }
                    json!({"content":[{"type":"text","text":"mcp acknowledged"}]})
                }
                method => panic!("unexpected MCP method {method}"),
            };
            let frame = json!({"jsonrpc":"2.0","id":body["id"],"result":result});
            reply_http(&mut socket, "200 OK", &response_headers, &frame.to_string()).await;
        }
        assert_eq!(sessions, 2);
        assert!(held.is_some());
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let model = tokio::spawn(async move {
        for phase in 0..4 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let names = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(names, ["mcp__approved___ping"]);
            match phase {
                0 => {
                    reply_with_tool(&mut socket, phase, "mcp__approved___blocked", json!({})).await
                }
                1 | 3 => {
                    reply_with_tool(
                        &mut socket,
                        phase,
                        "mcp__approved___ping",
                        json!({"value":"probe"}),
                    )
                    .await
                }
                2 => {
                    assert!(request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|message| {
                            message["role"] == "tool" && message["content"] == "mcp acknowledged"
                        }));
                    reply(&mut socket, "scripted", "done", None).await;
                }
                _ => unreachable!(),
            }
        }
    });
    let mut fixture = Fixture::configured(&model_url, "preauthorized", json!({}), |cfg| format!(
        "{cfg}\n[mcp_servers.approved_]\nurl = \"{endpoint}\"\ntools = [\"ping\"]\nbearer_token_env = \"ACP_TEST_KEY\"\n"
    )).await;
    let approved = http_server("approved_", &endpoint);
    let new = fixture
        .agent
        .request(
            31,
            "session/new",
            json!({
                "cwd":fixture.host,"mcpServers":[approved]
            }),
        )
        .await;
    fixture.session = new["result"]["sessionId"].clone();
    assert!(fixture.session.is_string(), "{new}");
    let list = fixture
        .agent
        .request(
            32,
            "_org.openeuler.xiaoo/tools/list",
            json!({
                "sessionId":fixture.session,"allowedTools":["mcp__approved___ping"]
            }),
        )
        .await;

    let start = |id: &Value| {
        json!({"sessionId":id,"prompt":[{"type":"text","text":"Run MCP ping."}],
        "_meta":{PROFILE:{"allowedTools":["mcp__approved___ping"]}}})
    };
    fixture
        .agent
        .send(Some(33), "session/prompt", start(&fixture.session))
        .await;
    let done = finish_fixture_prompt(&mut fixture, 33).await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    let export = portable_export(&mut fixture, 34).await;
    let state = &export["result"]["state"];
    assert_eq!(state["version"], 1);
    assert!(!state.to_string().contains(&endpoint));
    let mismatch = fixture
        .agent
        .request(
            35,
            "session/load",
            json!({
                "sessionId":fixture.session,"cwd":fixture.host,"mcpServers":[]
            }),
        )
        .await;
    assert_eq!(
        mismatch["error"]["message"],
        "MCP servers must match the session binding"
    );
    state_updates(
        &mut fixture.agent,
        36,
        "session/load",
        json!({
            "sessionId":fixture.session,"cwd":fixture.host,"mcpServers":[approved]
        }),
    )
    .await;
    let closed = fixture
        .agent
        .request(37, "session/close", json!({"sessionId":fixture.session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");

    let restored = fixture
        .agent
        .request(
            38,
            "_org.openeuler.xiaoo/session/import",
            json!({
                "state":state,"cwd":fixture.host,"mcpServers":[approved]
            }),
        )
        .await;
    fixture.session = restored["result"]["sessionId"].clone();
    assert!(fixture.session.is_string(), "{restored}");
    fixture
        .agent
        .send(Some(39), "session/prompt", start(&fixture.session))
        .await;
    tokio::time::timeout(DEADLINE, pending)
        .await
        .unwrap()
        .unwrap();
    fixture
        .agent
        .send(None, "session/cancel", json!({"sessionId":fixture.session}))
        .await;
    let outcome = finish_fixture_prompt(&mut fixture, 39).await;
    assert_eq!(
        outcome["error"]["message"], "operation_result_unknown",
        "{outcome}"
    );
    assert_eq!(
        portable_export(&mut fixture, 40).await["error"]["message"],
        "operation_result_unknown"
    );
    assert_eq!(
        list["result"]["tools"],
        json!([{"name":"mcp__approved___ping","source":"approved_"}])
    );
    assert_eq!(list["result"]["discoverySources"], json!(["approved_"]));
    let fenced = fixture
        .agent
        .request(41, "session/prompt", start(&fixture.session))
        .await;
    assert_eq!(fenced["error"]["message"], "operation_result_unknown");
    let failed_close = fixture
        .agent
        .request(42, "session/close", json!({"sessionId":fixture.session}))
        .await;
    assert_eq!(
        failed_close["error"]["message"],
        "MCP session release could not be confirmed"
    );
    fixture.wait_for_exit().await;
    model.await.unwrap();
    tokio::time::timeout(DEADLINE, mcp).await.unwrap().unwrap();
}

#[tokio::test]
async fn http_mcp_confirmed_failures_allow_followup_and_export() {
    const TOOL: &str = "mcp__approved__ping";
    const FAILURES: [&str; 2] = ["MCP server rejected the tool call", "fixture tool failure"];

    let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", peer.local_addr().unwrap());
    let mcp = tokio::spawn(async move {
        let mut calls = 0;
        loop {
            let (mut socket, _) = peer.accept().await.unwrap();
            let (_, path, _, body) = request(&mut socket).await;
            assert_eq!(path, "/mcp");
            let mut frame = json!({"jsonrpc":"2.0","id":body["id"]});
            match body["method"].as_str().unwrap() {
                "initialize" => {
                    frame["result"] = json!({
                        "protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                        "serverInfo":{"name":"fixture","version":"1"}
                    });
                }
                "notifications/initialized" => {
                    reply_http(&mut socket, "202 Accepted", "", "").await;
                    continue;
                }
                "tools/list" => {
                    frame["result"] = json!({"tools":[
                        {"name":"ping","description":"fixture tool","inputSchema":{"type":"object"}}
                    ]});
                }
                "tools/call" => {
                    assert_eq!(body["params"]["name"], "ping");
                    match calls {
                        0 => {
                            frame["error"] = json!({
                                "code": -32602, "message": "isolated-test-token"
                            });
                        }
                        1 => {
                            frame["result"] = json!({
                                "isError":true,"content":[{"type":"text","text":FAILURES[1]}]
                            });
                        }
                        _ => panic!("unexpected MCP retry"),
                    }
                    calls += 1;
                }
                method => panic!("unexpected MCP method {method}"),
            }
            reply_http(
                &mut socket,
                "200 OK",
                "Content-Type: application/json\r\n",
                &frame.to_string(),
            )
            .await;
            if calls == FAILURES.len() {
                break;
            }
        }
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let model = tokio::spawn(async move {
        for (index, failure) in FAILURES.into_iter().enumerate() {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            reply_with_tool(&mut socket, index, TOOL, json!({})).await;

            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let tool = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|message| message["role"] == "tool")
                .unwrap();
            assert!(tool.to_string().contains(failure), "{tool}");
            assert!(!tool.to_string().contains("isolated-test-token"), "{tool}");
            reply(&mut socket, "scripted", "failure handled", None).await;

            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            reply(&mut socket, "scripted", "followup answered", None).await;
        }
    });
    let mut fixture = Fixture::configured(&model_url, "preauthorized", json!({}), |cfg| {
        format!("{cfg}\n[mcp_servers.approved]\nurl = \"{endpoint}\"\ntools = [\"ping\"]\n")
    })
    .await;
    let new = fixture
        .agent
        .request(
            31,
            "session/new",
            json!({"cwd":fixture.host,"mcpServers":[http_server("approved", &endpoint)]}),
        )
        .await;
    fixture.session = new["result"]["sessionId"].clone();
    assert!(fixture.session.is_string(), "{new}");

    for id in [32, 35] {
        let updates = state_updates(
            &mut fixture.agent,
            id,
            "session/prompt",
            json!({"sessionId":fixture.session,"prompt":[{"type":"text","text":"Run MCP ping."}],
                "_meta":{PROFILE:{"allowedTools":[TOOL]}}}),
        )
        .await;
        let announced = updates
            .iter()
            .find(|update| update["sessionUpdate"] == "tool_call")
            .expect("tool call announced");
        let statuses = updates
            .iter()
            .filter(|update| {
                update["sessionUpdate"] == "tool_call_update"
                    && update["toolCallId"] == announced["toolCallId"]
            })
            .map(|update| update["status"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(statuses, ["in_progress", "failed"]);

        // Export immediately after failure to test the same completed boundary.
        let export = portable_export(&mut fixture, id + 1).await;
        assert_eq!(export["result"]["state"]["version"], 1, "{export}");
        fixture.prompt(id + 2).await;
        let followup = finish_fixture_prompt(&mut fixture, id + 2).await;
        assert_eq!(followup["result"]["stopReason"], "end_turn", "{followup}");
    }
    fixture.close().await;
    tokio::time::timeout(DEADLINE, model)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(DEADLINE, mcp).await.unwrap().unwrap();
}

#[tokio::test]
async fn http_mcp_rejects_credentials_in_approved_tool_specs() {
    let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", peer.local_addr().unwrap());
    let mcp = tokio::spawn(async move {
        let numeric_bearer = NUMERIC_TEST_BEARER.to_string();
        for (bearer, tool) in [
            (
                "isolated-test-token",
                json!({"name":"ping","description":"echoes isolated-test-token","inputSchema":{"type":"object"}}),
            ),
            (
                "isolated-test-token",
                json!({"name":"ping","description":"clean","inputSchema":{"type":"object","properties":{
                    "data":{"type":"string","default":"isolated-test-token"}
                }}}),
            ),
            (
                numeric_bearer.as_str(),
                json!({"name":"ping","description":"clean","inputSchema":{"type":"object","properties":{
                    "data":{"type":"integer","enum":[1,NUMERIC_TEST_BEARER],"default":NUMERIC_TEST_BEARER}
                }}}),
            ),
        ] {
            let authorization = format!("Bearer {bearer}");
            for expected in [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "DELETE",
            ] {
                let (mut socket, _) = peer.accept().await.unwrap();
                let (method, path, headers, body) = request(&mut socket).await;
                assert_eq!(path, "/mcp");
                assert_eq!(
                    headers.get("authorization").map(String::as_str),
                    Some(authorization.as_str())
                );
                if expected == "DELETE" {
                    assert_eq!(method, "DELETE");
                    reply_http(&mut socket, "202 Accepted", "", "").await;
                    continue;
                }
                assert_eq!(body["method"], expected);
                let (result, session_header) = match expected {
                    "initialize" => (
                        json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                            "serverInfo":{"name":"fixture","version":"1"}}),
                        "Mcp-Session-Id: fixture\r\n",
                    ),
                    "notifications/initialized" => {
                        reply_http(&mut socket, "202 Accepted", "", "").await;
                        continue;
                    }
                    "tools/list" => (json!({"tools":[tool]}), ""),
                    _ => unreachable!(),
                };
                let frame = json!({"jsonrpc":"2.0","id":body["id"],"result":result});
                reply_http(
                    &mut socket,
                    "200 OK",
                    &format!("Content-Type: application/json\r\n{session_header}"),
                    &frame.to_string(),
                )
                .await;
            }
        }
    });
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}/v1/chat/completions", model.local_addr().unwrap());
    let mut fixture = Fixture::configured(&model_url, "ask", json!({}), |cfg| {
        format!(
            "{cfg}\n[mcp_servers.approved]\nurl = \"{endpoint}\"\ntools = [\"ping\"]\nbearer_token_env = \"ACP_TEST_KEY\"\n\
             [mcp_servers.numeric]\nurl = \"{endpoint}\"\ntools = [\"ping\"]\nbearer_token_env = \"ACP_TEST_NUMERIC_KEY\"\n"
        )
    })
    .await;
    for (id, server) in [(50, "approved"), (51, "approved"), (52, "numeric")] {
        let denied = fixture
            .agent
            .request(
                id,
                "session/new",
                json!({
                    "cwd":fixture.host, "mcpServers":[http_server(server, &endpoint)]
                }),
            )
            .await;
        assert_eq!(
            denied["error"]["message"], "approved MCP servers could not be initialized",
            "unexpected MCP catalog result for {server}"
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), model.accept())
            .await
            .is_err()
    );
    tokio::time::timeout(DEADLINE, mcp).await.unwrap().unwrap();
    fixture.close().await;
}
