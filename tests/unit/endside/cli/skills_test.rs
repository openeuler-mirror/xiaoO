use super::*;
use std::fs;
use tempfile::tempdir;
use xiaoo_shared::skills_support::SkillsSection;

#[test]
fn skill_resolution_uses_the_explicit_workspace() {
    let workspace = tempdir().unwrap().path().join("workspace");
    let file_cfg = FileConfig {
        skills: Some(SkillsSection {
            dirs: Some(vec!["team-skills".to_string()]),
            ..SkillsSection::default()
        }),
        ..FileConfig::default()
    };

    let resolved = resolve_skills_config_from_file(&file_cfg, &workspace);

    assert_eq!(
        resolved.skills_dirs.first(),
        Some(&workspace.join(PROJECT_SKILLS_DIR))
    );
    assert!(resolved
        .skills_dirs
        .contains(&workspace.join("team-skills")));
}

#[test]
fn configured_dirs_survive_default_identity_collisions() {
    let home = Path::new("/home/alice");
    let file_cfg = FileConfig {
        skills: Some(SkillsSection {
            dirs: Some(vec![
                "team-skills".to_string(),
                "/opt/custom-skills".to_string(),
            ]),
            ..SkillsSection::default()
        }),
        ..FileConfig::default()
    };

    let context = build_skill_context(&file_cfg, home, Some(home));
    assert_eq!(
        context.configured_dirs,
        vec![
            home.join("team-skills"),
            PathBuf::from("/opt/custom-skills")
        ]
    );

    let workspace = Path::new("/usr/lib");
    let context = build_skill_context(&file_cfg, workspace, Some(home));
    assert_eq!(
        context.configured_dirs,
        vec![
            workspace.join("team-skills"),
            PathBuf::from("/opt/custom-skills"),
        ]
    );
}

#[test]
fn explicit_missing_skill_config_is_an_error() {
    let missing = tempdir().unwrap().path().join("missing.toml");
    let config_path = ResolvedConfigPath {
        path: missing,
        source: xiaoo_shared::config::ConfigPathSource::Explicit,
    };

    let error = try_load_skill_config(Some(&config_path)).unwrap_err();

    assert!(error.contains("config file not found"), "{error}");
}

#[test]
fn skill_config_loads_the_explicit_resolved_path() {
    let temp = tempdir().unwrap();
    let config_path = temp.path().join("custom.toml");
    fs::write(&config_path, "[skills]\ndirs = [\"team-skills\"]\n").unwrap();
    let resolved = ResolvedConfigPath {
        path: config_path,
        source: xiaoo_shared::config::ConfigPathSource::Explicit,
    };

    let config = try_load_skill_config(Some(&resolved)).unwrap();

    assert_eq!(
        config.skills.unwrap().dirs,
        Some(vec!["team-skills".to_string()])
    );
}

#[test]
fn copy_dir_rejects_destination_inside_source() {
    let temp = tempdir().unwrap();
    let src = temp.path().join("skills");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("SKILL.md"), "test").unwrap();

    let err = copy_dir_recursive(&src, &src.join("nested")).unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[cfg(unix)]
#[test]
fn copied_executable_runs_during_concurrent_process_creation() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let temp = tempdir().unwrap();
    let src = temp.path().join("src");
    fs::create_dir(&src).unwrap();
    {
        let _permit = xiaoo_shared::process_support::write_permit_blocking();
        fs::write(src.join("product-executable.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    }
    fs::set_permissions(
        src.join("product-executable.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let spawns = std::thread::spawn({
        let stop = Arc::clone(&stop);
        move || {
            for _ in 0..512 {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                xiaoo_shared::process_support::output_blocking(&mut std::process::Command::new(
                    "/bin/true",
                ))
                .unwrap();
            }
        }
    });
    let dest = temp.path().join("dest");
    let copied = copy_dir_recursive(&src, &dest);
    let result = copied
        .and_then(|_| {
            xiaoo_shared::process_support::spawn_std_blocking(&mut std::process::Command::new(
                dest.join("product-executable.sh"),
            ))
        })
        .and_then(|mut child| child.wait());
    stop.store(true, Ordering::Release);
    spawns.join().unwrap();
    assert!(result.unwrap().success());
}
