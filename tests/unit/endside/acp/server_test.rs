use super::*;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};
use xiaoo_shared::gateway::controlled_delegation::{ClientCommand, ClientOperations};

#[tokio::test]
async fn failed_prompt_blocks_export_after_a_passthrough_terminal_command() {
    let _loopback = xiaoo_shared::testing::direct_loopback_http();
    let workspace = tempfile::tempdir().unwrap();
    let key = workspace.path().join("model-key");
    std::fs::write(&key, "acp-passthrough-test-credential").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = Arc::new(Server::new(
        serde_json::from_value(json!({
            "default_model": "test",
            "delegation": {"permission": "preauthorized"},
            "models": {"test": {
                "provider": "openai",
                "model": "test",
                "api_base": format!("http://{}/v1/chat/completions", listener.local_addr().unwrap()),
                "api_key_file": key
            }}
        }))
        .unwrap(),
    ));
    let init = server.clone();
    let new = server.clone();
    let prompt = server.clone();
    let agent = Agent
        .builder()
        .on_receive_request(
            async move |request: acp::InitializeRequest,
                        responder: Responder<acp::InitializeResponse>,
                        _| { responder.respond_with_result(init.initialize(request)) },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::NewSessionRequest,
                        responder: Responder<acp::NewSessionResponse>,
                        connection| {
                responder.respond_with_result(new.new_session(request, connection).await)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::PromptRequest,
                        responder: Responder<acp::PromptResponse>,
                        connection| {
                prompt.prompt(request, responder, connection).await
            },
            agent_client_protocol::on_receive_request!(),
        );
    let client = Client
        .builder()
        .on_receive_request(
            async |request: acp::CreateTerminalRequest,
                   responder: Responder<acp::CreateTerminalResponse>,
                   _| {
                assert_eq!(request.command, "touch");
                assert_eq!(request.args, ["created-by-argv"]);
                assert!(Command::new(request.command)
                    .args(request.args)
                    .current_dir(request.cwd.unwrap())
                    .status()
                    .await
                    .unwrap()
                    .success());
                responder.respond(acp::CreateTerminalResponse::new("test-terminal"))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async |_: acp::WaitForTerminalExitRequest,
                   responder: Responder<acp::WaitForTerminalExitResponse>,
                   _| {
                responder.respond(acp::WaitForTerminalExitResponse::new(
                    acp::TerminalExitStatus::new().exit_code(0),
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async |_: acp::TerminalOutputRequest,
                   responder: Responder<acp::TerminalOutputResponse>,
                   _| {
                responder.respond(acp::TerminalOutputResponse::new("", false))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async |_: acp::ReleaseTerminalRequest,
                   responder: Responder<acp::ReleaseTerminalResponse>,
                   _| { responder.respond(acp::ReleaseTerminalResponse::new()) },
            agent_client_protocol::on_receive_request!(),
        );

    timeout(
        CLOSE_TIMEOUT,
        client.connect_with(agent, async move |connection: ConnectionTo<Agent>| {
            connection
                .send_request(
                    acp::InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(acp::ClientCapabilities::new().terminal(true)),
                )
                .block_task()
                .await?;
            let cwd = workspace.path();
            let session_id = connection
                .send_request(acp::NewSessionRequest::new(cwd))
                .block_task()
                .await?
                .session_id;
            let request = ExportRequest { session_id: session_id.clone() };
            server.export_session(request.clone()).await?;
            let session = server.session(&session_id).await?;
            let prompt = connection
                .send_request(acp::PromptRequest::new(
                    session_id.clone(),
                    vec![acp::ContentBlock::Text(acp::TextContent::new("Run a tool"))],
                ))
                .block_task();
            let fail_after_terminal = async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut content_length = None;
                loop {
                    let mut line = String::new();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = Some(value.trim().parse::<usize>().unwrap());
                        }
                    }
                }
                let mut body = vec![0; content_length.unwrap()];
                socket.read_exact(&mut body).await.unwrap();
                let result = session
                    .delegation
                    .as_ref()
                    .unwrap()
                    .run_terminal(ClientCommand {
                        command: "touch".into(),
                        args: vec!["created-by-argv".into()],
                        cwd: cwd.to_str().unwrap().into(),
                        timeout: CLOSE_TIMEOUT,
                        output_byte_limit: 1024,
                        read_only: false,
                    })
                    .await
                    .unwrap();
                assert_eq!(result.exit_code, Some(0));
                socket
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
            };
            let (prompt, ()) = tokio::join!(prompt, fail_after_terminal);
            assert_eq!(prompt.unwrap_err().message, "prompt failed");
            assert!(cwd.join("created-by-argv").is_file());
            assert_eq!(
                server.export_session(request).await.unwrap_err().message,
                "workspace changed during an incomplete prompt"
            );
            server.close(&session_id).await?;
            Ok(())
        }),
    )
    .await
    .unwrap()
    .unwrap();
}
