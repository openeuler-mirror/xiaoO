use super::{
    resolve_configured_skill_dirs, resolve_skills_config, SkillsSection,
    DEFAULT_MAX_LISTING_DESCRIPTION_CHARS, PROJECT_SKILLS_DIR, SYSTEM_SKILLS_DIR,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const WORKSPACE: &str = "/work/project";
const HOME: &str = "/home/alice";

#[test]
fn default_skills_config_uses_shared_directory_order() {
    let config = resolve_skills_config(None, Path::new(WORKSPACE), Some(Path::new(HOME)));
    assert_eq!(
        config.skills_dirs,
        vec![
            PathBuf::from(WORKSPACE).join(PROJECT_SKILLS_DIR),
            PathBuf::from(HOME).join(".xiaoo/skills"),
            PathBuf::from(SYSTEM_SKILLS_DIR),
        ]
    );
    assert!(!config.allow_scripts);
    assert!(config.disabled.is_empty());
    assert_eq!(
        config.max_listing_description_chars,
        DEFAULT_MAX_LISTING_DESCRIPTION_CHARS
    );
}

#[test]
fn configured_extra_dirs_are_trimmed_resolved_and_deduped() {
    let section = SkillsSection {
        dirs: Some(vec![
            " .xiaoo/skills ".to_string(),
            PROJECT_SKILLS_DIR.to_string(),
            "./.xiaoo/skills".to_string(),
            SYSTEM_SKILLS_DIR.to_string(),
            "/usr/lib/.xiaoo/skills/".to_string(),
            "/opt/custom-skills".to_string(),
            " /opt/custom-skills/ ".to_string(),
            "~/.xiaoo/skills".to_string(),
            "~/.xiaoo/skills/".to_string(),
            "relative-skills".to_string(),
            "/work/project/relative-skills/".to_string(),
        ]),
        allow_scripts: Some(true),
        disabled: vec!["legacy-review".to_string()],
        max_listing_description_chars: Some(80),
    };

    let config = resolve_skills_config(Some(&section), Path::new(WORKSPACE), Some(Path::new(HOME)));
    let unique: BTreeSet<&PathBuf> = config.skills_dirs.iter().collect();
    assert_eq!(
        unique.len(),
        config.skills_dirs.len(),
        "directories must be unique"
    );
    assert_eq!(
        config.skills_dirs,
        vec![
            PathBuf::from(WORKSPACE).join(PROJECT_SKILLS_DIR),
            PathBuf::from("/opt/custom-skills"),
            PathBuf::from(WORKSPACE).join("relative-skills"),
            PathBuf::from(HOME).join(".xiaoo/skills"),
            PathBuf::from(SYSTEM_SKILLS_DIR),
        ]
    );
    assert!(config.allow_scripts);
    assert_eq!(config.disabled.len(), 1);
    assert_eq!(config.max_listing_description_chars, 80);
}

#[test]
fn configured_dir_ending_with_dot_xiaoo_skills_is_not_dropped() {
    let custom_dir = "/data/team/.xiaoo/skills";
    let section = SkillsSection {
        dirs: Some(vec![custom_dir.to_string()]),
        ..SkillsSection::default()
    };

    let config = resolve_skills_config(Some(&section), Path::new(WORKSPACE), Some(Path::new(HOME)));

    assert!(config.skills_dirs.contains(&PathBuf::from(custom_dir)));
}

#[test]
fn configured_dirs_survive_project_user_identity_collision() {
    let home = Path::new(HOME);
    let custom_dir = "/opt/custom-skills";
    let section = SkillsSection {
        dirs: Some(vec![custom_dir.to_string()]),
        ..SkillsSection::default()
    };

    let configured = resolve_configured_skill_dirs(Some(&section), home, Some(home));
    let config = resolve_skills_config(Some(&section), home, Some(home));

    assert_eq!(configured, vec![PathBuf::from(custom_dir)]);
    assert_eq!(
        config.skills_dirs,
        vec![
            home.join(PROJECT_SKILLS_DIR),
            PathBuf::from(custom_dir),
            PathBuf::from(SYSTEM_SKILLS_DIR),
        ]
    );
}

#[test]
fn configured_dirs_survive_project_system_identity_collision() {
    let workspace = Path::new("/usr/lib");
    let custom_dir = "/opt/custom-skills";
    let section = SkillsSection {
        dirs: Some(vec![custom_dir.to_string()]),
        ..SkillsSection::default()
    };

    let configured =
        resolve_configured_skill_dirs(Some(&section), workspace, Some(Path::new(HOME)));
    let config = resolve_skills_config(Some(&section), workspace, Some(Path::new(HOME)));

    assert_eq!(configured, vec![PathBuf::from(custom_dir)]);
    assert_eq!(
        config.skills_dirs,
        vec![
            workspace.join(PROJECT_SKILLS_DIR),
            PathBuf::from(custom_dir),
            PathBuf::from(HOME).join(".xiaoo/skills"),
        ]
    );
}

#[test]
fn missing_home_does_not_fall_back_to_the_process_home() {
    let config = resolve_skills_config(None, Path::new(WORKSPACE), None);

    assert_eq!(
        config.skills_dirs,
        vec![
            PathBuf::from(WORKSPACE).join(PROJECT_SKILLS_DIR),
            PathBuf::from(SYSTEM_SKILLS_DIR),
        ]
    );
}

#[cfg(unix)]
#[test]
fn symlinked_duplicate_directory_is_deduped() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    let real_dir = workspace.join("real-skills");
    let link_dir = workspace.join("linked-skills");
    std::fs::create_dir_all(&real_dir).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    symlink(&real_dir, &link_dir).unwrap();

    let section = SkillsSection {
        dirs: Some(vec![
            real_dir.to_string_lossy().into_owned(),
            link_dir.to_string_lossy().into_owned(),
        ]),
        ..SkillsSection::default()
    };
    let config = resolve_skills_config(Some(&section), &workspace, Some(&home));

    assert_eq!(
        config
            .skills_dirs
            .iter()
            .filter(|dir| *dir == &real_dir || *dir == &link_dir)
            .count(),
        1
    );
    assert!(config.skills_dirs.contains(&real_dir));
}
