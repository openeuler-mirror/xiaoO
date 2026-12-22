use super::{compact_report, CompactReport};
use crate::daemon_config::DaemonConfig;

fn report_with(compact_section: &str) -> CompactReport {
    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("config.toml");
    std::fs::write(
        &path,
        format!("[llm]\nprovider = \"ollama\"\nmodel = \"test\"\n{compact_section}"),
    )
    .expect("write config");
    compact_report(&DaemonConfig::load_from(&path).expect("config"))
}

#[test]
fn reports_defaults_without_section_and_configured_attempt_timeout() {
    let report = report_with("");
    assert!(!report.configured);
    assert!(report.valid);
    assert_eq!(report.effective.blocking_ratio, 0.9);
    assert_eq!(report.effective.summary_llm_attempt_timeout_secs, 600);
    assert!(!report
        .configured_fields
        .contains(&"summary_llm_attempt_timeout_secs"));

    let report = report_with("\n[compact]\nsummary_llm_attempt_timeout_secs = 300\n");
    assert!(report.valid);
    assert_eq!(report.effective.summary_llm_attempt_timeout_secs, 300);
    assert!(report
        .configured_fields
        .contains(&"summary_llm_attempt_timeout_secs"));
}

#[test]
fn rejects_invalid_threshold_order_and_zero_budgets() {
    let report = report_with(
        "\n[compact]\nauto_compact_ratio = 0.95\nblocking_ratio = 0.9\nsummary_max_tokens = 0\nsummary_llm_attempt_timeout_secs = 0\n",
    );
    assert!(!report.valid);
    assert!(report
        .errors
        .iter()
        .any(|issue| issue.code == "invalid_threshold_order"));
    assert!(report
        .errors
        .iter()
        .any(|issue| issue.path == "compact.summary_max_tokens"));
    assert!(report
        .errors
        .iter()
        .any(|issue| issue.path == "compact.summary_llm_attempt_timeout_secs"));
}
