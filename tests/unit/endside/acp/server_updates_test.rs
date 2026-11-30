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
