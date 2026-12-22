use std::path::{Path, PathBuf};

use crate::cli::config::FileConfig;
use xiaoo_api::skills::SkillRegistry;
use xiaoo_api::skills::{audit_skill_directory, FileSkillRegistry, SkillAuditOptions};
use xiaoo_shared::config::ResolvedConfigPath;
use xiaoo_shared::skills_support::{
    resolve_configured_skill_dirs, resolve_skills_config, SkillsConfig, PROJECT_SKILLS_DIR,
    SYSTEM_SKILLS_DIR,
};

#[derive(clap::Subcommand)]
pub(super) enum SkillCommands {
    /// List all installed skills
    List,
    /// Show details of a specific skill
    Show { name: String },
    /// Run security audit on a skill directory
    Audit { path: String },
    /// Install a skill from a local directory or git URL
    Install { source: String },
    /// Remove an installed skill
    Remove { name: String },
}

pub(super) fn resolve_skills_config_from_file(
    file_cfg: &FileConfig,
    workspace: &Path,
) -> SkillsConfig {
    resolve_skills_config(
        file_cfg.skills.as_ref(),
        workspace,
        dirs::home_dir().as_deref(),
    )
}

fn try_load_skill_config(config_path: Option<&ResolvedConfigPath>) -> Result<FileConfig, String> {
    match config_path {
        Some(resolved) => FileConfig::try_load_resolved_lenient(resolved, false),
        None => Ok(FileConfig::default()),
    }
}

fn load_skill_config(config_path: Option<&ResolvedConfigPath>) -> FileConfig {
    try_load_skill_config(config_path).unwrap_or_else(|error| {
        eprintln!("[config] {error}");
        std::process::exit(1);
    })
}

struct SkillCommandContext {
    workspace: PathBuf,
    skills_config: SkillsConfig,
    configured_dirs: Vec<PathBuf>,
}

fn build_skill_context(
    file_cfg: &FileConfig,
    workspace: &Path,
    home: Option<&Path>,
) -> SkillCommandContext {
    let section = file_cfg.skills.as_ref();
    SkillCommandContext {
        workspace: workspace.to_path_buf(),
        skills_config: resolve_skills_config(section, workspace, home),
        configured_dirs: resolve_configured_skill_dirs(section, workspace, home),
    }
}

fn load_skill_context(config_path: Option<&ResolvedConfigPath>) -> SkillCommandContext {
    let file_cfg = load_skill_config(config_path);
    let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = dirs::home_dir();
    build_skill_context(&file_cfg, &workspace, home.as_deref())
}

fn resolved_project_dir(skills_config: &SkillsConfig, workspace: &Path) -> PathBuf {
    skills_config
        .skills_dirs
        .first()
        .cloned()
        .unwrap_or_else(|| workspace.join(PROJECT_SKILLS_DIR))
}

fn user_skills_dir() -> Option<PathBuf> {
    xiaoo_shared::skills_support::user_skills_dir()
}

fn system_skills_dir() -> PathBuf {
    PathBuf::from(SYSTEM_SKILLS_DIR)
}

pub(super) fn handle_skill_command(
    command: SkillCommands,
    config_path: Option<&ResolvedConfigPath>,
) {
    match command {
        SkillCommands::List => {
            let context = load_skill_context(config_path);
            let skills_config = context.skills_config;
            let registry = FileSkillRegistry::new(&skills_config);
            let skills = registry.list_skills();
            if skills.is_empty() {
                println!("No skills installed.");
                for d in &skills_config.skills_dirs {
                    println!("  Skills directory: {}", d.display());
                }
                return;
            }
            println!("{:<20} DESCRIPTION", "NAME");
            println!("{:<20} -----------", "----");
            for s in skills.iter() {
                // spec 访问器取全文：`max-listing-description-chars` 只截断
                // prompt 清单视图，`skill list` 是管理视图，与 `skill show` /
                // 管理 API 同口径输出全文（兜底用清单截断文本）
                let description = registry
                    .get_skill(&s.skill_id)
                    .map(|spec| spec.description().to_string())
                    .unwrap_or_else(|| s.description.clone());
                println!("{:<20} {}", s.skill_id, description);
            }
            println!("\n{} skill(s) found.", skills.len());
        }
        SkillCommands::Show { name } => {
            let context = load_skill_context(config_path);
            let skills_config = context.skills_config;
            let registry = FileSkillRegistry::new(&skills_config);
            match registry.get_skill(&name) {
                Some(spec) => {
                    println!("Skill: {}", spec.skill_id());
                    println!("Description: {}", spec.description());
                    if !spec.arguments().is_empty() {
                        println!("Arguments: {}", spec.arguments().join(", "));
                    }
                    if let Some(hint) = spec.argument_hint() {
                        println!("Argument hint: {}", hint);
                    }
                    println!("Context: {:?}", spec.context());
                    println!("User invocable: {}", spec.user_invocable());
                    if let Some(loc) = spec.location() {
                        println!("Location: {}", loc.display());
                    }
                    println!("\n--- Prompt ---\n{}", spec.full_prompt());
                }
                None => {
                    eprintln!("Skill '{}' not found.", name);
                    std::process::exit(1);
                }
            }
        }
        SkillCommands::Audit { path } => {
            let dir = PathBuf::from(&path);
            if !dir.is_dir() {
                eprintln!("Not a directory: {}", path);
                std::process::exit(1);
            }
            let report = audit_skill_directory(&dir, &SkillAuditOptions::default());
            println!("Audited: {}", dir.display());
            println!("Files scanned: {}", report.files_scanned);
            if report.is_clean() {
                println!("Result: CLEAN");
            } else {
                println!("Result: {} issue(s) found:", report.findings.len());
                for (i, f) in report.findings.iter().enumerate() {
                    println!("  {}. {}", i + 1, f);
                }
                std::process::exit(1);
            }
        }
        SkillCommands::Install { source } => {
            // Skill management and the runtime must resolve the same config
            // path: explicit `--config`/`XIAOO_CONFIG` missing files are
            // errors here too.
            let context = load_skill_context(config_path);
            let workspace = context.workspace;
            let skills_config = context.skills_config;
            let is_git = source.ends_with(".git")
                || source.starts_with("https://")
                || source.starts_with("http://")
                || source.starts_with("git@")
                || source.starts_with("file://");

            // Extract skill name first (before cloning/downloading)
            let skill_name = if is_git {
                extract_repo_name(&source)
            } else {
                let p = PathBuf::from(&source);
                p.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown")
                    .strip_suffix(".git")
                    .unwrap_or(p.file_name().and_then(|n| n.to_str()).unwrap_or("unknown"))
                    .to_string()
            };

            if skill_name.contains("..") || skill_name.contains('/') || skill_name.contains('\\') {
                eprintln!("Invalid skill name: {}", skill_name);
                std::process::exit(1);
            }

            let project_dir = resolved_project_dir(&skills_config, &workspace);
            let project_dest = project_dir.join(&skill_name);
            let user_root = user_skills_dir();
            let user_dest = user_root.as_ref().map(|d| d.join(&skill_name));
            let system_root = system_skills_dir();
            let system_dest = system_root.join(&skill_name);
            let config_dests = context
                .configured_dirs
                .into_iter()
                .map(|dir| dir.join(&skill_name))
                .collect::<Vec<_>>();

            if project_dest.exists() {
                eprintln!(
                    "Skill '{}' already installed at {} (project level, highest priority)",
                    skill_name,
                    project_dest.display()
                );
                std::process::exit(1);
            }

            for config_dest in &config_dests {
                if config_dest.exists() {
                    eprintln!(
                        "Skill '{}' already installed at {} (config directory, medium priority)",
                        skill_name,
                        config_dest.display()
                    );
                    std::process::exit(1);
                }
            }

            if let Some(ref user_d) = user_dest {
                if user_d.exists() {
                    eprintln!(
                        "Skill '{}' already installed at {} (user level)",
                        skill_name,
                        user_d.display()
                    );
                    std::process::exit(1);
                }
            }

            if system_dest.exists() {
                eprintln!(
                    "Skill '{}' already installed at {} (system level, built-in skill)",
                    skill_name,
                    system_dest.display()
                );
                std::process::exit(1);
            }

            let src_dir = if is_git {
                let tmp = std::env::temp_dir().join(&skill_name);
                let _ = std::fs::remove_dir_all(&tmp);
                println!("Cloning {} ...", source);
                let status = xiaoo_shared::process_support::status_blocking(
                    std::process::Command::new("git").args([
                        "clone",
                        "--depth",
                        "1",
                        &source,
                        tmp.to_str().unwrap_or("."),
                    ]),
                );
                match status {
                    Ok(s) if s.success() => {}
                    Ok(s) => {
                        eprintln!("git clone failed: {}", s);
                        std::process::exit(1);
                    }
                    Err(e) => {
                        eprintln!("Failed to run git: {}", e);
                        std::process::exit(1);
                    }
                }
                let _ = std::fs::remove_dir_all(tmp.join(".git"));
                tmp
            } else {
                let p = PathBuf::from(&source);
                if !p.is_dir() {
                    eprintln!("Not a directory: {}", source);
                    std::process::exit(1);
                }
                p
            };

            // Validate that source directory contains a valid skill (SKILL.md or SKILL.toml)
            let has_manifest =
                src_dir.join("SKILL.md").exists() || src_dir.join("SKILL.toml").exists();
            if !has_manifest {
                eprintln!("Error: Source directory is not a valid skill directory.");
                eprintln!("A valid skill directory must contain either SKILL.md or SKILL.toml.");
                if is_git {
                    let _ = std::fs::remove_dir_all(&src_dir);
                }
                std::process::exit(1);
            }

            // Install to user directory by default
            // Users can manually copy to project level or config directories to override
            // System level (/usr/lib/.xiaoo/skills) is reserved for built-in skills only
            let dest = user_dest.unwrap_or_else(|| project_dir.join(&skill_name));

            // Audit is currently disabled by default; use `xiaoo skill audit <path>` for manual checks.

            if let Err(e) = copy_dir_recursive(&src_dir, &dest) {
                eprintln!("Failed to install: {}", e);
                if is_git {
                    let _ = std::fs::remove_dir_all(&src_dir);
                }
                std::process::exit(1);
            }
            if is_git {
                let _ = std::fs::remove_dir_all(&src_dir);
            }
            println!("Installed skill '{}' to {}", skill_name, dest.display());
        }
        SkillCommands::Remove { name } => {
            let context = load_skill_context(config_path);
            let workspace = context.workspace;
            let skills_config = context.skills_config;
            if name.contains("..") || name.contains('/') || name.contains('\\') {
                eprintln!("Invalid skill name: {}", name);
                std::process::exit(1);
            }

            let project_root = resolved_project_dir(&skills_config, &workspace);
            let project_dir = project_root.join(&name);
            let user_root = user_skills_dir();
            let user_dir = user_root.as_ref().map(|d| d.join(&name));
            let system_root = system_skills_dir();
            let system_dir = system_root.join(&name);
            let config_dirs = context
                .configured_dirs
                .into_iter()
                .map(|dir| dir.join(&name))
                .collect::<Vec<_>>();

            // Priority: remove from highest priority level first
            // 1. Project level (highest)
            if project_dir.is_dir() {
                if let Err(e) = std::fs::remove_dir_all(&project_dir) {
                    eprintln!("Failed to remove from project: {}", e);
                    std::process::exit(1);
                }
                println!(
                    "Removed skill '{}' from {} (project level, highest priority).",
                    name,
                    project_dir.display()
                );

                // Warn if config dirs still exist
                for config_dir in &config_dirs {
                    if config_dir.is_dir() {
                        eprintln!(
                            "Warning: Skill '{}' still exists at {} (config directory).",
                            name,
                            config_dir.display()
                        );
                    }
                }

                // Warn if user level still exists
                if let Some(ref user_d) = user_dir {
                    if user_d.is_dir() {
                        eprintln!(
                            "Warning: Skill '{}' still exists at {} (user level).",
                            name,
                            user_d.display()
                        );
                    }
                }

                // Warn if system level still exists
                if system_dir.is_dir() {
                    eprintln!(
                        "Warning: Skill '{}' still exists at {} (system level, built-in skill).",
                        name,
                        system_dir.display()
                    );
                }
                return;
            }

            // 2. Config directories (medium)
            for config_dir in &config_dirs {
                if config_dir.is_dir() {
                    if let Err(e) = std::fs::remove_dir_all(config_dir) {
                        eprintln!("Failed to remove from config directory: {}", e);
                        std::process::exit(1);
                    }
                    println!(
                        "Removed skill '{}' from {} (config directory).",
                        name,
                        config_dir.display()
                    );

                    // Warn if other config dirs or user/system still exist
                    for other_config_dir in &config_dirs {
                        if other_config_dir != config_dir && other_config_dir.is_dir() {
                            eprintln!(
                                "Warning: Skill '{}' still exists at {} (other config directory).",
                                name,
                                other_config_dir.display()
                            );
                        }
                    }

                    if let Some(ref user_d) = user_dir {
                        if user_d.is_dir() {
                            eprintln!(
                                "Warning: Skill '{}' still exists at {} (user level).",
                                name,
                                user_d.display()
                            );
                        }
                    }

                    if system_dir.is_dir() {
                        eprintln!(
                            "Warning: Skill '{}' still exists at {} (system level, built-in skill).",
                            name,
                            system_dir.display()
                        );
                    }
                    return;
                }
            }

            // 3. User level
            if let Some(ref user_d) = user_dir {
                if user_d.is_dir() {
                    if let Err(e) = std::fs::remove_dir_all(user_d) {
                        eprintln!("Failed to remove from user directory: {}", e);
                        std::process::exit(1);
                    }
                    println!(
                        "Removed skill '{}' from {} (user level).",
                        name,
                        user_d.display()
                    );

                    // Warn if system level still exists
                    if system_dir.is_dir() {
                        eprintln!(
                            "Warning: Skill '{}' still exists at {} (system level, built-in skill).",
                            name,
                            system_dir.display()
                        );
                    }
                    return;
                }
            }

            // 4. System level (built-in skills only - requires root privileges to remove)
            if system_dir.is_dir() {
                eprintln!(
                    "Skill '{}' is a built-in skill at {} (system level).",
                    name,
                    system_dir.display()
                );
                eprintln!("Built-in skills require root privileges to remove.");
                eprintln!("To remove: sudo rm -rf {}", system_dir.display());
                std::process::exit(1);
            }

            // Skill not found anywhere
            eprintln!("Skill '{}' not found in any skills directory.", name);
            eprintln!("Checked directories:");
            eprintln!(
                "  - {} (project level, highest priority)",
                project_dir.display()
            );
            for config_dir in &config_dirs {
                eprintln!("  - {} (config directory)", config_dir.display());
            }
            if let Some(ref user_d) = user_dir {
                eprintln!("  - {} (user level)", user_d.display());
            }
            eprintln!(
                "  - {} (system level, built-in skills)",
                system_dir.display()
            );
            std::process::exit(1);
        }
    }
}

fn extract_repo_name(url: &str) -> String {
    let name = url.trim_end_matches('/').rsplit('/').next().unwrap_or(url);
    let name = name.rsplit(':').next().unwrap_or(name);
    let name = name.rsplit('/').next().unwrap_or(name);
    let name = name.strip_suffix(".git").unwrap_or(name);
    if name.is_empty() {
        format!("skill-{}", std::process::id())
    } else {
        name.to_string()
    }
}

fn copy_dir_recursive(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    reject_nested_copy(src, dest)?;
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let dst = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &dst)?;
        } else {
            let _permit = xiaoo_shared::process_support::write_permit_blocking();
            std::fs::copy(entry.path(), dst)?;
        }
    }
    Ok(())
}

fn reject_nested_copy(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    let src = src.canonicalize()?;
    let dest_parent = dest.parent().unwrap_or_else(|| std::path::Path::new("."));
    let dest_name = dest.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "destination has no name")
    })?;
    let dest_abs = dest_parent
        .canonicalize()
        .unwrap_or_else(|_| dest_parent.to_path_buf())
        .join(dest_name);

    if dest_abs.starts_with(&src) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination must not be inside source directory",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/cli/skills_test.rs"]
mod tests;
