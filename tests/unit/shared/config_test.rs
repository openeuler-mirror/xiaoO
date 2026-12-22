use super::{
    default_config_path, read_config_file, resolve_config_path_with, write_config_atomically,
    ConfigPathSource,
};
use crate::config_defaults::{cron_jobs_dir_from, default_cron_jobs_dir, platform_config_dir};
use std::ffi::OsStr;
use std::path::Path;
use tempfile::tempdir;

#[test]
fn explicit_path_wins_over_environment_and_default() {
    let resolved = resolve_config_path_with(
        Some(Path::new("/tmp/explicit.toml")),
        Some(OsStr::new("/tmp/from-env.toml")),
        Path::new("/tmp/default.toml"),
    );
    assert_eq!(resolved.path, Path::new("/tmp/explicit.toml"));
    assert_eq!(resolved.source, ConfigPathSource::Explicit);
    assert!(resolved.is_explicit());
}

#[test]
fn environment_path_wins_over_default() {
    let resolved = resolve_config_path_with(
        None,
        Some(OsStr::new("/tmp/from-env.toml")),
        Path::new("/tmp/default.toml"),
    );
    assert_eq!(resolved.path, Path::new("/tmp/from-env.toml"));
    assert_eq!(resolved.source, ConfigPathSource::Environment);
    assert!(resolved.is_explicit());
}

#[test]
fn blank_explicit_and_environment_fall_back_to_default() {
    for (explicit, env) in [
        (Some(Path::new("")), Some(OsStr::new(""))),
        (Some(Path::new("   ")), Some(OsStr::new("  "))),
        (None, None),
    ] {
        let resolved = resolve_config_path_with(explicit, env, Path::new("/tmp/default.toml"));
        assert_eq!(resolved.path, Path::new("/tmp/default.toml"));
        assert_eq!(resolved.source, ConfigPathSource::Default);
        assert!(!resolved.is_explicit());
    }
}

#[test]
fn blank_explicit_lets_environment_win() {
    let resolved = resolve_config_path_with(
        Some(Path::new("  ")),
        Some(OsStr::new("/tmp/from-env.toml")),
        Path::new("/tmp/default.toml"),
    );
    assert_eq!(resolved.path, Path::new("/tmp/from-env.toml"));
    assert_eq!(resolved.source, ConfigPathSource::Environment);
}

#[test]
fn paths_with_spaces_are_not_trimmed() {
    let resolved = resolve_config_path_with(
        Some(Path::new("/tmp/my config.toml")),
        None,
        Path::new("/tmp/default.toml"),
    );
    assert_eq!(resolved.path, Path::new("/tmp/my config.toml"));
}

#[test]
fn default_config_path_ends_with_xiaoo_config_toml() {
    let path = default_config_path().expect("platform default path");
    assert!(path.ends_with(Path::new("xiaoo").join("config.toml")));
}

#[test]
fn cron_default_dir_uses_the_same_platform_root_as_config() {
    let root = platform_config_dir().expect("platform config root");
    let cron_dir = default_cron_jobs_dir().expect("cron jobs dir");
    assert_eq!(Path::new(&cron_dir), root.join("cron"));
}

#[test]
fn cron_default_dir_without_platform_root_is_an_error() {
    let error = cron_jobs_dir_from(None).expect_err("missing platform root must fail");
    assert!(error.to_string().contains("platform config directory"));
}

#[test]
fn read_missing_config_returns_none() {
    let temp = tempdir().expect("tempdir");
    let missing = temp.path().join("missing.toml");
    assert!(read_config_file(&missing).expect("read missing").is_none());
}

#[test]
fn read_config_returns_content() {
    let temp = tempdir().expect("tempdir");
    let path = temp.path().join("config.toml");
    std::fs::write(&path, "[llm]\nprovider = \"local\"\n").expect("write config");
    assert_eq!(
        read_config_file(&path).expect("read config").as_deref(),
        Some("[llm]\nprovider = \"local\"\n")
    );
}

#[test]
fn atomic_write_creates_and_replaces_content_without_leftover_temp() {
    let temp = tempdir().expect("tempdir");
    let path = temp.path().join("config.toml");

    write_config_atomically(&path, "first").expect("first write");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");

    write_config_atomically(&path, "second").expect("second write");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");

    let entries = std::fs::read_dir(temp.path())
        .expect("read dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect::<Vec<_>>();
    assert_eq!(entries, vec![std::ffi::OsString::from("config.toml")]);
}

#[test]
fn atomic_write_creates_missing_parent_directories() {
    let temp = tempdir().expect("tempdir");
    let path = temp.path().join("nested").join("xiaoo").join("config.toml");

    write_config_atomically(&path, "created").expect("write nested config");

    assert_eq!(
        std::fs::read_to_string(&path).expect("read config"),
        "created"
    );
    let entries = std::fs::read_dir(path.parent().expect("parent"))
        .expect("read dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect::<Vec<_>>();
    assert_eq!(entries, vec![std::ffi::OsString::from("config.toml")]);
}

#[cfg(unix)]
#[test]
fn atomic_write_preserves_existing_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let path = temp.path().join("config.toml");
    std::fs::write(&path, "old").expect("write config");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("chmod");

    write_config_atomically(&path, "new").expect("write config");

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o640);
}
