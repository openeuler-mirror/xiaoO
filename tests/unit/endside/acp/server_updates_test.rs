use super::*;

#[path = "server_test.rs"]
mod terminal;

#[tokio::test]
async fn current_thread_drains_updates_past_the_former_queue_capacity() {
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let updates = TurnUpdates {
        sender,
        cancel: cancel.clone(),
        delivery_failed: Arc::default(),
    };
    // Hold the receiver until the synchronous producer exceeds the former capacity.
    let count = 257;
    for index in 0..count {
        updates
            .emit(acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(index.to_string().into()),
            ))
            .unwrap();
    }
    assert_eq!(receiver.len(), count);
    for index in 0..count {
        let Some(QueuedUpdate::Notification(update)) = receiver.recv().await else {
            panic!("output update {index} missing");
        };
        assert!(matches!(
            HistoryEvent::capture(&update),
            Some(HistoryEvent::Assistant { text }) if text == index.to_string()
        ));
    }
    assert!(!cancel.is_cancelled());
}

#[tokio::test]
async fn current_thread_cancellation_wakes_flush_without_losing_queued_updates() {
    let (sender, receiver) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let updates = TurnUpdates {
        sender,
        cancel: cancel.clone(),
        delivery_failed: Arc::default(),
    };
    let count = 257;
    for _ in 0..count {
        updates
            .emit(acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new("text".into()),
            ))
            .unwrap();
    }
    let flush = updates.flush();
    tokio::pin!(flush);
    assert!(futures_util::poll!(&mut flush).is_pending());
    cancel.cancel();
    assert!(flush.await.is_err());
    assert_eq!(receiver.len(), count + 1);
    assert!(!updates.delivery_failed.load(Ordering::Acquire));
}

#[tokio::test]
async fn producer_panic_drains_updates_and_preserves_the_confirmed_write() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use xiaoo_shared::gateway::controlled_delegation::ClientOperations;

    let (client, server) = tokio::io::duplex(4096);
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut client_read = BufReader::new(client_read);
    let (server_read, server_write) = tokio::io::split(server);
    let (connections, mut connection) = mpsc::channel(1);
    let agent = Agent.builder().name("test-agent").on_receive_request(
        async move |_: acp::InitializeRequest,
                    responder: Responder<acp::InitializeResponse>,
                    connection| {
            connections.send(connection).await.unwrap();
            responder.respond_with_result(Ok(acp::InitializeResponse::new(ProtocolVersion::V1)))
        },
        agent_client_protocol::on_receive_request!(),
    );
    let driver = tokio::spawn(agent.connect_to(ByteStreams::new(
        server_write.compat_write(),
        server_read.compat(),
    )));
    client_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n")
        .await
        .unwrap();
    let delegation = Arc::new(Delegation::new(
        connection.recv().await.unwrap(),
        acp::SessionId::new("test-session"),
        &Default::default(),
        Default::default(),
    ));
    let (sender, receiver) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let updates = TurnUpdates {
        sender,
        cancel: cancel.clone(),
        delivery_failed: Arc::default(),
    };
    delegation.start(cancel.clone(), updates.clone(), false, Arc::default());
    let producer = tokio::spawn({
        let delegation = Arc::clone(&delegation);
        async move {
            delegation
                .write_text("/client/file", "data".into())
                .await
                .unwrap();
            updates
                .emit(acp::SessionUpdate::AgentMessageChunk(
                    acp::ContentChunk::new("before panic".into()),
                ))
                .unwrap();
            panic!("producer failed after the acknowledged write");
        }
    });
    let mut drained = Vec::new();
    let drain = drain_prompt_updates(
        receiver,
        |update| drained.push(update),
        producer,
        Some(&delegation),
    );
    let acknowledge = async {
        let mut line = String::new();
        client_read.read_line(&mut line).await.unwrap();
        let init: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(init["result"]["protocolVersion"], 1);
        line.clear();
        client_read.read_line(&mut line).await.unwrap();
        let write: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(write["method"], "fs/write_text_file");
        assert_eq!(write["params"]["path"], "/client/file");
        assert_eq!(write["params"]["content"], "data");
        let response = json!({"jsonrpc":"2.0","id":write["id"],"result":{}});
        client_write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
    };
    let ((result, (outcome, changed_workspace)), ()) =
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(drain, acknowledge)
        })
        .await
        .unwrap();

    assert!(result.unwrap_err().is_panic());
    assert!(matches!(outcome, DelegationOutcome::Settled));
    assert!(
        changed_workspace,
        "an interrupted prompt with a confirmed write must block export"
    );
    assert!(cancel.is_cancelled());
    assert!(matches!(
        &drained[..],
        [QueuedUpdate::Notification(update)] if matches!(
            HistoryEvent::capture(update),
            Some(HistoryEvent::Assistant {text}) if text == "before panic"
        )
    ));
    driver.abort();
    let _ = driver.await;
}
