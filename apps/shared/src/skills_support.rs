//! Skills 配置词汇再导出与 `[skills]` 配置节 schema。
//!
//! 应用层（endside / serverside）的 serde 配置字段需要命名 [`SkillsConfig`]
//! 才能从配置文件反序列化与持有，无法下沉为粗粒度函数（应用必须命名该类型），
//! 故作为配置词汇再导出。该类型属于 skill crate，因 xiaoo-api 冻结不能再导出，
//! 由 shared 这一层承接。其余 skill 内部实现类型不向应用导出。
//!
//! [`SkillsSection`]（`[skills]` 配置节的文件形态）就地定义：daemon / TUI /
//! CLI 三端解析同一份 config.toml，节 schema（字段、键名、别名）与截断上限
//! 的缺省回落在此单一声明，防三份本地拷贝漂移。目录装配优先级也收敛到
//! [`resolve_skills_config`]，各端不得各自拼一份目录列表。

pub use skill::{SkillsConfig, DEFAULT_MAX_LISTING_DESCRIPTION_CHARS};

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// Workspace-level skills directory.
pub const PROJECT_SKILLS_DIR: &str = ".xiaoo/skills";
/// System-level skills directory (built-in skill packages).
pub const SYSTEM_SKILLS_DIR: &str = "/usr/lib/.xiaoo/skills";

/// User-level skills directory (`~/.xiaoo/skills`), when a home is known.
pub fn user_skills_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| user_skills_dir_for(&home))
}

fn user_skills_dir_for(home: &Path) -> PathBuf {
    home.join(".xiaoo").join("skills")
}

/// `[skills]` 配置节的文件形态（daemon / TUI / CLI 三端共用同一 schema）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillsSection {
    /// Additional skill directories to scan (besides the default locations).
    #[serde(default)]
    pub dirs: Option<Vec<String>>,
    /// Allow skills to include script files (.sh, .bash, etc.).
    #[serde(default)]
    pub allow_scripts: Option<bool>,
    /// Skill IDs that should remain installed but not be loaded.
    #[serde(default)]
    pub disabled: Vec<String>,
    /// L1 skill 清单 description 截断上限（Unicode 标量数，默认 250）。
    /// 只影响 prompt 清单视图；管理 API / `skill show` 走 spec 访问器取全文
    #[serde(
        default,
        rename = "max-listing-description-chars",
        alias = "max_listing_description_chars"
    )]
    pub max_listing_description_chars: Option<usize>,
}

impl SkillsSection {
    /// 解析 L1 清单 description 截断上限：节缺省或字段缺省时回落
    /// [`DEFAULT_MAX_LISTING_DESCRIPTION_CHARS`]。三端 resolve 共用同一
    /// 回落来源，防默认值漂移
    pub fn resolve_listing_limit(section: Option<&SkillsSection>) -> usize {
        section
            .and_then(|skills| skills.max_listing_description_chars)
            .unwrap_or(DEFAULT_MAX_LISTING_DESCRIPTION_CHARS)
    }
}

/// 按统一优先级装配技能目录：
/// 1. `workspace/.xiaoo/skills`
/// 2. `[skills].dirs` 里的用户目录（与默认目录重复的条目不重复加入；
///    相对路径按 `workspace` 解析，`~` 按 `home` 展开）
/// 3. `home/.xiaoo/skills`（仅在提供 `home` 时）
/// 4. 系统目录 `/usr/lib/.xiaoo/skills`
///
/// `allow_scripts` 缺省 false，`disabled` 缺省为空，截断上限回落到
/// [`DEFAULT_MAX_LISTING_DESCRIPTION_CHARS`]。
pub fn resolve_skills_config(
    section: Option<&SkillsSection>,
    workspace: &Path,
    home: Option<&Path>,
) -> SkillsConfig {
    let directories = resolve_skill_directories(section, workspace, home);

    SkillsConfig {
        skills_dirs: directories.all,
        allow_scripts: section
            .and_then(|skills| skills.allow_scripts)
            .unwrap_or(false),
        disabled: section
            .map(|skills| skills.disabled.iter().cloned().collect())
            .unwrap_or_default(),
        max_listing_description_chars: SkillsSection::resolve_listing_limit(section),
        ..SkillsConfig::default()
    }
}

/// Returns the `[skills].dirs` entries that survive default-directory
/// filtering and identity deduplication, in runtime scan order.
///
/// Unlike deriving these from [`SkillsConfig::skills_dirs`], this keeps the
/// configured entries when the project/user/system defaults collapse onto the
/// same physical directory.
pub fn resolve_configured_skill_dirs(
    section: Option<&SkillsSection>,
    workspace: &Path,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    resolve_skill_directories(section, workspace, home).configured
}

struct ResolvedSkillDirectories {
    configured: Vec<PathBuf>,
    all: Vec<PathBuf>,
}

fn resolve_skill_directories(
    section: Option<&SkillsSection>,
    workspace: &Path,
    home: Option<&Path>,
) -> ResolvedSkillDirectories {
    let project_dir = normalize_path(&workspace.join(PROJECT_SKILLS_DIR));
    let user_dir = home.map(|home| normalize_path(&user_skills_dir_for(home)));
    let system_dir = normalize_path(Path::new(SYSTEM_SKILLS_DIR));
    let project_identity = path_identity(&project_dir);
    let user_identity = user_dir.as_deref().map(path_identity);
    let system_identity = path_identity(&system_dir);
    let mut seen = HashSet::from([project_identity.clone()]);
    let mut skills_dirs = vec![project_dir];
    let mut configured_dirs = Vec::new();

    if let Some(extra_dirs) = section.and_then(|skills| skills.dirs.as_ref()) {
        for dir in extra_dirs {
            let dir = dir.trim();
            if dir.is_empty() {
                continue;
            }
            let path = resolve_configured_dir(dir, workspace, home);
            let identity = path_identity(&path);
            if identity == project_identity
                || user_identity.as_ref() == Some(&identity)
                || identity == system_identity
            {
                continue;
            }
            if seen.insert(identity) {
                configured_dirs.push(path.clone());
                skills_dirs.push(path);
            }
        }
    }
    if let (Some(user_dir), Some(user_identity)) = (user_dir.as_ref(), user_identity.as_ref()) {
        if seen.insert(user_identity.clone()) {
            skills_dirs.push(user_dir.clone());
        }
    }
    // Priority 4: System level (lowest) - for built-in skills like xiaoo-guardian
    if seen.insert(system_identity) {
        skills_dirs.push(system_dir);
    }

    ResolvedSkillDirectories {
        configured: configured_dirs,
        all: skills_dirs,
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::CurDir) {
            normalized.push(component.as_os_str());
        }
    }
    normalized
}

fn path_identity(path: &Path) -> PathBuf {
    let normalized = normalize_path(path);
    std::fs::canonicalize(&normalized).unwrap_or(normalized)
}

fn resolve_configured_dir(dir: &str, workspace: &Path, home: Option<&Path>) -> PathBuf {
    let expanded = match home {
        Some(home) if dir == "~" => home.to_path_buf(),
        Some(home) => {
            let rest = dir.strip_prefix("~/").or_else(|| dir.strip_prefix("~\\"));
            rest.map_or_else(|| PathBuf::from(dir), |rest| home.join(rest))
        }
        None => PathBuf::from(dir),
    };

    let path = if expanded.is_absolute() || dir.starts_with('~') {
        expanded
    } else {
        workspace.join(expanded)
    };
    normalize_path(&path)
}

#[cfg(test)]
#[path = "../../../tests/unit/shared/skills_support_test.rs"]
mod tests;
