use super::{extract_context_length_from_raw, find_model_summary, ModelSummary};

#[test]
fn find_model_summary_matches_gemini_prefixed_names() {
    let models = vec![ModelSummary::new("gemini-2.5-pro")];
    let found = find_model_summary(&models, "models/gemini-2.5-pro");
    assert!(found.is_some());
}

#[test]
fn extract_context_length_from_raw_finds_max_input_tokens() {
    let raw = serde_json::json!({
        "id": "claude-sonnet",
        "max_input_tokens": 200000
    });

    assert_eq!(extract_context_length_from_raw(&raw), Some(200000));
}

#[tokio::test]
async fn catalog_retries_after_failure_and_caches_success() {
    let mut server = mockito::Server::new_async().await;
    let config = crate::resolve_config(crate::ResolveInput {
        provider: Some("local".into()),
        base_url: Some(server.url()),
        ..Default::default()
    })
    .unwrap();
    let failed = server
        .mock("GET", "/models")
        .with_status(503)
        .create_async()
        .await;
    let lookup = || super::model_output_limit(&config, "retry-model");
    assert_eq!(lookup().await, None);
    failed.assert_async().await;
    failed.remove_async().await;

    let recovered = server
        .mock("GET", "/models")
        .with_body(r#"{"data":[{"id":"retry-model","max_output_tokens":8192}]}"#)
        .expect(1)
        .create_async()
        .await;
    assert_eq!(lookup().await, Some(8192));
    assert_eq!(lookup().await, Some(8192));
    recovered.assert_async().await;
}
