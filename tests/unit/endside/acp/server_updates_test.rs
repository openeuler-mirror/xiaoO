use super::*;

#[path = "server_test.rs"]
mod terminal;

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn full_update_queue_waits_for_capacity_without_cancelling() {
    let (sender, mut receiver) = mpsc::channel(UPDATE_BUFFER);
    let cancel = CancellationToken::new();
    let updates = TurnUpdates {
        sender,
        cancel: cancel.clone(),
        delivery_failed: Arc::default(),
    };
    let (full, wait_for_full) = oneshot::channel();

    let producer = tokio::spawn(async move {
        let send = |index: usize| {
            updates.emit(acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(index.to_string().into()),
            ))
        };
        for index in 0..UPDATE_BUFFER {
            send(index).unwrap();
        }
        full.send(()).unwrap();
        send(UPDATE_BUFFER).unwrap();
    });

    wait_for_full.await.unwrap();
    assert_eq!(receiver.len(), UPDATE_BUFFER);
    assert!(!producer.is_finished());
    for index in 0..=UPDATE_BUFFER {
        let Some(QueuedUpdate::Notification(update)) = receiver.recv().await else {
            panic!("output update {index} missing");
        };
        assert!(matches!(
            HistoryEvent::capture(&update),
            Some(HistoryEvent::Assistant { text }) if text == index.to_string()
        ));
    }
    producer.await.unwrap();
    assert!(!cancel.is_cancelled());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cancellation_wakes_a_full_queue_with_the_receiver_open() {
    let (sender, receiver) = mpsc::channel(UPDATE_BUFFER);
    let cancel = CancellationToken::new();
    let updates = TurnUpdates {
        sender,
        cancel: cancel.clone(),
        delivery_failed: Arc::default(),
    };
    let (full, ready) = oneshot::channel();
    let producer = tokio::spawn({
        let updates = updates.clone();
        async move {
            let message =
                || acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("text".into()));
            for _ in 0..UPDATE_BUFFER {
                updates.emit(message()).unwrap();
            }
            full.send(()).unwrap();
            updates.emit(message())
        }
    });

    ready.await.unwrap();
    assert_eq!(receiver.len(), UPDATE_BUFFER);
    assert!(!producer.is_finished());
    cancel.cancel();
    assert!(tokio::time::timeout(Duration::from_secs(2), producer)
        .await
        .expect("cancel must wake the producer")
        .unwrap()
        .is_err());
    assert_eq!(receiver.len(), UPDATE_BUFFER);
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
    ));
    let (sender, receiver) = mpsc::channel(UPDATE_BUFFER);
    let cancel = CancellationToken::new();
    let updates = TurnUpdates {
        sender,
        cancel: cancel.clone(),
        delivery_failed: Arc::default(),
    };
    delegation.start(cancel.clone(), updates.clone(), false);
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
