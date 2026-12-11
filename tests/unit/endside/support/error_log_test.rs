use super::visible_error_summary;

#[test]
fn summary_strips_request_body() {
    let summary =
        visible_error_summary("API error: HTTP 502 Bad Gateway\nRequest body: secret prompt");
    assert_eq!(summary, "API error: HTTP 502 Bad Gateway");
}

#[test]
fn summary_compacts_and_truncates() {
    let error = format!("failed   {}\nsecond line", "x".repeat(400));
    let summary = visible_error_summary(&error);
    assert!(summary.len() < error.len());
    assert!(summary.ends_with("..."));
    assert!(!summary.contains('\n'));
}

#[test]
fn summary_keeps_compression_timeout_hint_untruncated() {
    let error = "core runtime execution failed: compression error: compression failed: llm error: LLM request failed after 2 attempts: timeout. summary LLM attempt timeout is 120s (2 attempts); increase [compact] summary_llm_attempt_timeout_secs (e.g. 300) in the config file for slow models/gateways";
    let summary = visible_error_summary(error);
    assert!(
        summary.contains("summary_llm_attempt_timeout_secs"),
        "{summary}"
    );
    assert!(!summary.ends_with("..."), "{summary}");
}
