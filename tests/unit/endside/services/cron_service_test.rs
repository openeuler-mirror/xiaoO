use super::load_cron_snapshot;
use std::fs;
use tempfile::tempdir;

#[test]
fn daemon_only_cron_field_does_not_discard_tui_jobs_dir() {
    let temp = tempdir().expect("tempdir");
    let jobs_dir = temp.path().join("cron-jobs");
    fs::create_dir_all(&jobs_dir).expect("create cron dir");
    fs::write(
        jobs_dir.join("jobs.toml"),
        r#"
[[job]]
name = "nightly"
cron = "0 0 * * *"
prompt = "hello"
"#,
    )
    .expect("write jobs");
    let config_path = temp.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            "[cron]\njobs_dir = {:?}\ndefault_timeout_secs = 123\nmax_concurrent_jobs = \"bad\"\n",
            jobs_dir.display().to_string()
        ),
    )
    .expect("write config");

    let (snapshot, jobs) = load_cron_snapshot(&config_path).expect("load cron snapshot");

    assert!(snapshot.cron_section_present);
    assert_eq!(snapshot.jobs_file, jobs_dir.join("jobs.toml"));
    assert_eq!(snapshot.default_timeout_secs, 123);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].name, "nightly");
    assert_eq!(jobs[0].timeout_secs, 123);
}
