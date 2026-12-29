use agent_contracts::backend::{
    OperationBackendBuildError, OperationError, SandboxPermissionCapability,
    SandboxPermissionGrantId, SandboxPermissionGrantRequest, SandboxPermissionScope,
    SandboxPolicyDenial,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::backend::normalize_absolute_host_path;

#[derive(Debug, Clone, Default)]
pub(crate) enum LocalIsolationConfig {
    #[default]
    None,
    MacosSeatbelt(PathIsolationConfig),
    LinuxBubblewrap(PathIsolationConfig),
    LinuxDynsandbox(LinuxDynsandboxOptions),
}

#[derive(Debug, Clone)]
pub(crate) struct LinuxDynsandboxOptions {
    roots: PathIsolationConfig,
}

#[derive(Debug, Clone)]
pub(crate) struct PathIsolationConfig {
    pub(crate) allow_network: bool,
    readable_roots: Vec<PathBuf>,
    writable_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LocalBackendPolicy {
    isolation: LocalIsolationConfig,
    grants: Arc<Mutex<GrantStore>>,
}

#[derive(Debug, Default)]
struct GrantStore {
    next_id: u64,
    grants: Vec<SandboxPermissionGrant>,
}

#[derive(Debug, Clone)]
struct SandboxPermissionGrant {
    id: SandboxPermissionGrantId,
    capability: SandboxPermissionCapability,
    path: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum LocalIsolationOptions {
    MacosSeatbelt {
        #[serde(default = "default_allow_network")]
        allow_network: bool,
        #[serde(default)]
        readable_roots: Vec<String>,
        #[serde(default)]
        writable_roots: Vec<String>,
    },
    LinuxBubblewrap {
        #[serde(default = "default_allow_network")]
        allow_network: bool,
        #[serde(default)]
        readable_roots: Vec<String>,
        #[serde(default)]
        writable_roots: Vec<String>,
    },
    LinuxDynsandbox {
        #[serde(default = "default_allow_network")]
        allow_network: bool,
        #[serde(default)]
        readable_roots: Vec<String>,
        #[serde(default)]
        writable_roots: Vec<String>,
        #[serde(default = "default_no_landlock")]
        no_landlock: bool,
    },
}

fn default_allow_network() -> bool {
    true
}

fn default_no_landlock() -> bool {
    true
}

impl LocalBackendPolicy {
    pub(crate) fn unrestricted() -> Self {
        Self {
            isolation: LocalIsolationConfig::None,
            grants: Arc::new(Mutex::new(GrantStore::default())),
        }
    }

    pub(crate) fn from_isolation_options(
        options: Option<LocalIsolationOptions>,
        workspace_root: &Path,
        temp_root: &Path,
    ) -> Result<Self, OperationBackendBuildError> {
        let Some(options) = options else {
            return Ok(Self::unrestricted());
        };

        match options {
            LocalIsolationOptions::MacosSeatbelt {
                allow_network,
                readable_roots,
                writable_roots,
            } => {
                if !cfg!(target_os = "macos") {
                    return Err(OperationBackendBuildError::Unsupported {
                        message: "macos_seatbelt isolation is only supported on macOS".to_string(),
                    });
                }
                Ok(Self {
                    isolation: LocalIsolationConfig::MacosSeatbelt(build_path_isolation_config(
                        allow_network,
                        readable_roots,
                        writable_roots,
                        workspace_root,
                        temp_root,
                    )?),
                    grants: Arc::new(Mutex::new(GrantStore::default())),
                })
            }
            LocalIsolationOptions::LinuxBubblewrap {
                allow_network,
                readable_roots,
                writable_roots,
            } => {
                if !cfg!(target_os = "linux") {
                    return Err(OperationBackendBuildError::Unsupported {
                        message: "linux_bubblewrap isolation is only supported on Linux"
                            .to_string(),
                    });
                }
                if !bubblewrap_available() {
                    return Err(OperationBackendBuildError::Unsupported {
                        message: "linux_bubblewrap isolation requires bubblewrap (bwrap) in PATH"
                            .to_string(),
                    });
                }
                Ok(Self {
                    isolation: LocalIsolationConfig::LinuxBubblewrap(build_path_isolation_config(
                        allow_network,
                        readable_roots,
                        writable_roots,
                        workspace_root,
                        temp_root,
                    )?),
                    grants: Arc::new(Mutex::new(GrantStore::default())),
                })
            }
            LocalIsolationOptions::LinuxDynsandbox {
                allow_network,
                readable_roots,
                writable_roots,
                no_landlock,
            } => {
                if !cfg!(target_os = "linux") {
                    return Err(OperationBackendBuildError::Unsupported {
                        message: "linux_dynsandbox isolation is only supported on Linux"
                            .to_string(),
                    });
                }
                if !linux_dynsandbox_available() {
                    return Err(OperationBackendBuildError::Unsupported {
                        message: "linux_dynsandbox isolation requires dyn-sandbox in PATH"
                            .to_string(),
                    });
                }
                let roots = build_path_isolation_config(
                    allow_network,
                    readable_roots,
                    writable_roots,
                    workspace_root,
                    temp_root,
                )?;
                tracing::info!(
                    "dyn-sandbox isolation enabled: allow_network={} no_landlock={} readable_roots={:?} writable_roots={:?}",
                    allow_network, no_landlock, roots.readable_roots, roots.writable_roots
                );
                Ok(Self {
                    isolation: LocalIsolationConfig::LinuxDynsandbox(LinuxDynsandboxOptions {
                        roots,
                    }),
                    grants: Arc::new(Mutex::new(GrantStore::default())),
                })
            }
        }
    }

    /// Return the normalized path so the caller performs I/O on the same
    /// resolution that passed the policy check instead of re-resolving the
    /// original path (which could be swapped to a symlink after the check).
    pub(crate) fn check_read(
        &self,
        path: &Path,
        operation: &str,
    ) -> Result<PathBuf, OperationError> {
        let Some((isolation_name, config)) = self.active_path_isolation() else {
            return Ok(path.to_path_buf());
        };
        let path = normalize_for_read(path)?;
        if config
            .readable_roots
            .iter()
            .any(|root| path_is_within(path.as_path(), root.as_path()))
            || self.is_granted(path.as_path(), SandboxPermissionCapability::Read)?
        {
            return Ok(path);
        }
        Err(sandbox_denial(
            isolation_name,
            operation,
            SandboxPermissionCapability::Read,
            path.as_path(),
        ))
    }

    /// Return the normalized path so the caller performs I/O on the same
    /// resolution that passed the policy check instead of re-resolving the
    /// original path (which could be swapped to a symlink after the check).
    pub(crate) fn check_write(
        &self,
        path: &Path,
        operation: &str,
    ) -> Result<PathBuf, OperationError> {
        let Some((isolation_name, config)) = self.active_path_isolation() else {
            return Ok(path.to_path_buf());
        };
        let path = normalize_for_write(path)?;
        if config
            .writable_roots
            .iter()
            .any(|root| path_is_within(path.as_path(), root.as_path()))
            || self.is_granted(path.as_path(), SandboxPermissionCapability::Write)?
        {
            return Ok(path);
        }
        Err(sandbox_denial(
            isolation_name,
            operation,
            SandboxPermissionCapability::Write,
            path.as_path(),
        ))
    }

    pub(crate) fn check_exec_cwd(&self, path: &Path) -> Result<PathBuf, OperationError> {
        let Some((isolation_name, config)) = self.active_path_isolation() else {
            return Ok(path.to_path_buf());
        };
        let path = normalize_for_read(path)?;
        if config
            .readable_roots
            .iter()
            .any(|root| path_is_within(path.as_path(), root.as_path()))
            || self.is_granted(path.as_path(), SandboxPermissionCapability::ExecCwd)?
        {
            return Ok(path);
        }
        Err(sandbox_denial(
            isolation_name,
            "bash",
            SandboxPermissionCapability::ExecCwd,
            path.as_path(),
        ))
    }

    /// Authorize a directory-entry metadata lookup while preserving lstat
    /// semantics: resolve the parent chain, but never follow the final entry.
    pub(crate) fn check_stat(
        &self,
        path: &Path,
        operation: &str,
    ) -> Result<PathBuf, OperationError> {
        let Some((isolation_name, config)) = self.active_path_isolation() else {
            return Ok(path.to_path_buf());
        };
        let normalized = normalize_absolute_host_path(path)?;
        let (Some(parent), Some(name)) = (normalized.parent(), normalized.file_name()) else {
            // Filesystem root has no parent entry; authorize it as a read path.
            return self.check_read(normalized.as_path(), operation);
        };
        let parent = normalize_for_write(parent)?;
        let entry = parent.join(name);
        // A resolvable final symlink is authorized by its target, matching the
        // read policy that grants are pinned to (the lstat result still uses
        // `entry`). A denial therefore carries the canonical target, which
        // `grant` accepts and a retry can match.
        if let Ok(target) = std::fs::canonicalize(entry.as_path()) {
            let target = normalize_absolute_host_path(target.as_path())?;
            if self.read_path_allowed(target.as_path(), &config)? {
                return Ok(entry);
            }
            return Err(sandbox_denial(
                isolation_name,
                operation,
                SandboxPermissionCapability::Read,
                target.as_path(),
            ));
        }
        // The final entry is missing, dangling, looping or otherwise not
        // resolvable. lstat does not follow it, so the parent chain is enough.
        if self.read_path_allowed(entry.as_path(), &config)? {
            return Ok(entry);
        }
        let denial_path = match normalize_for_write(entry.as_path()) {
            Ok(candidate) if candidate == entry => entry,
            _ => parent,
        };
        Err(sandbox_denial(
            isolation_name,
            operation,
            SandboxPermissionCapability::Read,
            denial_path.as_path(),
        ))
    }

    fn read_path_allowed(
        &self,
        path: &Path,
        config: &PathIsolationConfig,
    ) -> Result<bool, OperationError> {
        if config
            .readable_roots
            .iter()
            .any(|root| path_is_within(path, root.as_path()))
        {
            return Ok(true);
        }
        self.is_granted(path, SandboxPermissionCapability::Read)
    }

    pub(crate) fn sandbox_denial_for_path(
        &self,
        path: &Path,
        capability: SandboxPermissionCapability,
        operation: &str,
    ) -> Result<Option<SandboxPolicyDenial>, OperationError> {
        match capability {
            SandboxPermissionCapability::Read => {
                let Some(path) = resolve_for_denial(path, normalize_for_read)? else {
                    return Ok(None);
                };
                if !path.exists() || is_filesystem_root(path.as_path()) {
                    return Ok(None);
                }
                sandbox_denial_from_result(self.check_read(path.as_path(), operation).map(|_| ()))
            }
            SandboxPermissionCapability::Write => {
                let Some(path) = resolve_for_denial(path, normalize_for_write)? else {
                    return Ok(None);
                };
                if !is_authorizable_write_target(path.as_path()) {
                    return Ok(None);
                }
                sandbox_denial_from_result(self.check_write(path.as_path(), operation).map(|_| ()))
            }
            SandboxPermissionCapability::ExecCwd => {
                let Some(path) = resolve_for_denial(path, normalize_for_read)? else {
                    return Ok(None);
                };
                if !path.is_dir() || is_filesystem_root(path.as_path()) {
                    return Ok(None);
                }
                sandbox_denial_from_result(self.check_exec_cwd(path.as_path()).map(|_| ()))
            }
            SandboxPermissionCapability::ExecRuntime => Ok(None),
        }
    }

    pub(crate) fn seatbelt_profile(&self) -> Option<MacosSeatbeltProfile> {
        match &self.isolation {
            LocalIsolationConfig::None => None,
            LocalIsolationConfig::MacosSeatbelt(config) => {
                let grants = self.active_grants();
                if grants
                    .iter()
                    .any(|grant| grant.capability == SandboxPermissionCapability::ExecRuntime)
                {
                    return None;
                }
                Some(MacosSeatbeltProfile::from_config_and_grants(config, grants))
            }
            LocalIsolationConfig::LinuxBubblewrap(_) | LocalIsolationConfig::LinuxDynsandbox(_) => {
                None
            }
        }
    }

    /// Whether the isolation needs a piped stdin as a runtime control channel
    /// (e.g. dyn-sandbox's streaming AUTH flow, where `ALLOW`/`DENY` lines are
    /// written to stdin on demand).
    pub(crate) fn requires_stdin(&self) -> bool {
        matches!(self.isolation, LocalIsolationConfig::LinuxDynsandbox(_))
    }

    pub(crate) fn linux_dynsandbox_args(
        &self,
        cwd: &Path,
        extra: Option<&serde_json::Value>,
    ) -> Option<Vec<String>> {
        let LocalIsolationConfig::LinuxDynsandbox(options) = &self.isolation else {
            return None;
        };
        let grants = self.active_grants();
        if grants
            .iter()
            .any(|grant| grant.capability == SandboxPermissionCapability::ExecRuntime)
        {
            return None;
        }
        let mut readable = options.roots.readable_roots.clone();
        let mut writable = options.roots.writable_roots.clone();
        merge_grants_into_roots(&mut readable, &mut writable, grants);

        let mut args = Vec::new();
        for root in &readable {
            if writable.iter().any(|writable| writable == root) {
                continue;
            }
            args.push("--mount".to_string());
            args.push(format!("{}:ro", root.display()));
        }
        for root in &writable {
            args.push("--mount".to_string());
            args.push(format!("{}:rw", root.display()));
        }
        args.push("-c".to_string());
        args.push(cwd.to_string_lossy().into_owned());
        append_linux_dynsandbox_rules(&mut args, extra);
        Some(args)
    }

    pub(crate) fn bubblewrap_args(&self, cwd: &Path) -> Option<Vec<String>> {
        match &self.isolation {
            LocalIsolationConfig::LinuxBubblewrap(config) => {
                let grants = self.active_grants();
                if grants
                    .iter()
                    .any(|grant| grant.capability == SandboxPermissionCapability::ExecRuntime)
                {
                    return None;
                }
                Some(LinuxBubblewrapProfile::from_config_and_grants(config, grants).to_args(cwd))
            }
            LocalIsolationConfig::None
            | LocalIsolationConfig::MacosSeatbelt(_)
            | LocalIsolationConfig::LinuxDynsandbox(_) => None,
        }
    }

    pub(crate) fn grant(
        &self,
        request: SandboxPermissionGrantRequest,
    ) -> Result<SandboxPermissionGrantId, OperationError> {
        if request.denial.capability == SandboxPermissionCapability::ExecRuntime
            && request.scope != SandboxPermissionScope::Once
        {
            return Err(OperationError::Unsupported {
                message: "exec runtime sandbox bypass can only be granted for one retry"
                    .to_string(),
            });
        }

        // The grant is pinned to the path the operator was shown, but it must
        // still be canonical: check_* compares canonical request paths against
        // `grant.path`, so a lexical path containing a symlinked ancestor would
        // produce a grant that can never match. Reject non-canonical denial
        // paths explicitly instead of storing a silently useless grant; a path
        // swapped for a symlink after the denial also fails this check.
        let path = match request.denial.capability {
            SandboxPermissionCapability::ExecRuntime => PathBuf::new(),
            SandboxPermissionCapability::Read | SandboxPermissionCapability::ExecCwd => {
                let requested = Path::new(request.denial.path.as_str());
                let lexical = normalize_absolute_host_path(requested)?;
                if normalize_for_write(lexical.as_path())? != lexical {
                    return Err(OperationError::InvalidPath {
                        message: format!(
                            "refusing to grant non-canonical denial path: {}",
                            lexical.display()
                        ),
                    });
                }
                lexical
            }
            SandboxPermissionCapability::Write => {
                let requested = Path::new(request.denial.path.as_str());
                let lexical = normalize_absolute_host_path(requested)?;
                if normalize_for_write(lexical.as_path())? != lexical {
                    return Err(OperationError::InvalidPath {
                        message: format!(
                            "refusing to grant non-canonical denial path: {}",
                            lexical.display()
                        ),
                    });
                }
                if is_filesystem_root(lexical.as_path()) {
                    return Err(OperationError::InvalidPath {
                        message: format!(
                            "refusing to grant filesystem root: {}",
                            lexical.display()
                        ),
                    });
                }
                write_grant_root(lexical.as_path())
            }
        };
        let mut store = self.lock_grants()?;
        store.next_id += 1;
        let id = SandboxPermissionGrantId(store.next_id);
        store.grants.push(SandboxPermissionGrant {
            id,
            capability: request.denial.capability,
            path,
        });
        Ok(id)
    }

    pub(crate) fn revoke(&self, id: SandboxPermissionGrantId) -> Result<(), OperationError> {
        let mut store = self.lock_grants()?;
        store.grants.retain(|grant| grant.id != id);
        Ok(())
    }

    fn is_granted(
        &self,
        path: &Path,
        capability: SandboxPermissionCapability,
    ) -> Result<bool, OperationError> {
        let store = self.lock_grants()?;
        Ok(store
            .grants
            .iter()
            .any(|grant| grant.allows(capability) && path_is_within(path, grant.path.as_path())))
    }

    fn active_grants(&self) -> Vec<SandboxPermissionGrant> {
        let grants = self
            .grants
            .lock()
            .map(|store| store.grants.clone())
            .unwrap_or_default();
        // Validate outside the lock: resolving each grant hits the filesystem
        // and must not block grant/revoke/is_granted on a slow or network mount.
        grants
            .into_iter()
            .filter(|grant| grant_path_still_pinned(grant))
            .collect()
    }

    fn lock_grants(&self) -> Result<std::sync::MutexGuard<'_, GrantStore>, OperationError> {
        self.grants.lock().map_err(|_| OperationError::Transport {
            message: "local sandbox grant store lock poisoned".to_string(),
        })
    }

    fn active_path_isolation(&self) -> Option<(&'static str, &PathIsolationConfig)> {
        match &self.isolation {
            LocalIsolationConfig::None => None,
            LocalIsolationConfig::MacosSeatbelt(config) => Some(("macos_seatbelt", config)),
            LocalIsolationConfig::LinuxBubblewrap(config) => Some(("linux_bubblewrap", config)),
            LocalIsolationConfig::LinuxDynsandbox(options) => {
                Some(("linux_dynsandbox", &options.roots))
            }
        }
    }
}

impl SandboxPermissionGrant {
    fn allows(&self, requested: SandboxPermissionCapability) -> bool {
        match (self.capability, requested) {
            (SandboxPermissionCapability::Write, SandboxPermissionCapability::Read) => true,
            (SandboxPermissionCapability::ExecCwd, SandboxPermissionCapability::Read) => true,
            (granted, requested) => granted == requested,
        }
    }
}

/// Keep a grant only while its path still resolves to the location approved at
/// grant time. Sandbox profiles and mount arguments consume the grant path
/// directly, so a path replaced by a symlink after approval would otherwise let
/// the sandbox mount a directory the operator never approved.
fn grant_path_still_pinned(grant: &SandboxPermissionGrant) -> bool {
    if grant.capability == SandboxPermissionCapability::ExecRuntime {
        return true;
    }
    match normalize_for_write(grant.path.as_path()) {
        Ok(current) if current == grant.path => true,
        Ok(current) => {
            tracing::warn!(
                path = %grant.path.display(),
                resolved = %current.display(),
                "discarding sandbox grant whose path no longer resolves to the approved location"
            );
            false
        }
        Err(error) => {
            tracing::warn!(
                path = %grant.path.display(),
                %error,
                "discarding sandbox grant whose path cannot be resolved"
            );
            false
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MacosSeatbeltProfile {
    readable_roots: Vec<PathBuf>,
    writable_roots: Vec<PathBuf>,
    allow_network: bool,
}

impl MacosSeatbeltProfile {
    fn from_config_and_grants(
        config: &PathIsolationConfig,
        grants: Vec<SandboxPermissionGrant>,
    ) -> Self {
        let mut profile = Self {
            readable_roots: config.readable_roots.clone(),
            writable_roots: config.writable_roots.clone(),
            allow_network: config.allow_network,
        };
        merge_grants_into_roots(
            &mut profile.readable_roots,
            &mut profile.writable_roots,
            grants,
        );
        profile
    }

    pub(crate) fn to_profile_text(&self) -> String {
        let mut lines = vec![
            "(version 1)".to_string(),
            "(deny default)".to_string(),
            "(allow process*)".to_string(),
            "(allow sysctl-read)".to_string(),
            "(allow file-read-metadata)".to_string(),
            "(allow file-read* (subpath \"/bin\"))".to_string(),
            "(allow file-read* (subpath \"/sbin\"))".to_string(),
            "(allow file-read* (subpath \"/usr\"))".to_string(),
            "(allow file-read* (subpath \"/System\"))".to_string(),
            "(allow file-read* (subpath \"/Library/Apple\"))".to_string(),
            "(allow file-read* (literal \"/dev/null\"))".to_string(),
            "(allow file-write* (literal \"/dev/null\"))".to_string(),
        ];

        for root in &self.readable_roots {
            lines.push(format!(
                "(allow file-read* (literal {}))",
                profile_string(root)
            ));
            lines.push(format!(
                "(allow file-read* (subpath {}))",
                profile_string(root)
            ));
        }
        for root in &self.writable_roots {
            lines.push(format!(
                "(allow file-read* (literal {}))",
                profile_string(root)
            ));
            lines.push(format!(
                "(allow file-read* (subpath {}))",
                profile_string(root)
            ));
            lines.push(format!(
                "(allow file-write* (literal {}))",
                profile_string(root)
            ));
            lines.push(format!(
                "(allow file-write* (subpath {}))",
                profile_string(root)
            ));
        }
        if self.allow_network {
            lines.push("(allow network*)".to_string());
        }

        lines.join("\n")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LinuxBubblewrapProfile {
    readable_roots: Vec<PathBuf>,
    writable_roots: Vec<PathBuf>,
    allow_network: bool,
}

impl LinuxBubblewrapProfile {
    fn from_config_and_grants(
        config: &PathIsolationConfig,
        grants: Vec<SandboxPermissionGrant>,
    ) -> Self {
        let mut profile = Self {
            readable_roots: config.readable_roots.clone(),
            writable_roots: config.writable_roots.clone(),
            allow_network: config.allow_network,
        };
        merge_grants_into_roots(
            &mut profile.readable_roots,
            &mut profile.writable_roots,
            grants,
        );
        profile
    }

    pub(crate) fn to_args(&self, cwd: &Path) -> Vec<String> {
        let mut builder = BubblewrapArgsBuilder::new();
        builder.arg("--die-with-parent");
        builder.arg("--unshare-user");
        builder.arg("--unshare-ipc");
        builder.arg("--unshare-pid");
        builder.arg("--unshare-uts");
        builder.arg("--unshare-cgroup-try");
        if !self.allow_network {
            builder.arg("--unshare-net");
        }
        builder.bind_runtime_roots();

        for root in &self.readable_roots {
            if self.writable_roots.iter().any(|writable| writable == root) {
                continue;
            }
            builder.ro_bind(root, root);
        }
        for root in &self.writable_roots {
            builder.rw_bind(root, root);
        }

        builder.ensure_directory(cwd);
        builder.arg("--chdir");
        builder.arg(cwd);
        builder.into_args()
    }
}

struct BubblewrapArgsBuilder {
    args: Vec<String>,
    dirs: Vec<PathBuf>,
}

impl BubblewrapArgsBuilder {
    fn new() -> Self {
        Self {
            args: Vec::new(),
            dirs: Vec::new(),
        }
    }

    fn arg(&mut self, value: impl BubblewrapArg) {
        self.args.push(value.into_arg());
    }

    fn bind_runtime_roots(&mut self) {
        for root in ["/usr", "/bin", "/sbin", "/lib", "/lib64"] {
            let path = Path::new(root);
            if path.exists() {
                self.ro_bind(path, path);
            }
        }
        for root in ["/proc", "/dev"] {
            let path = Path::new(root);
            if path.exists() {
                self.arg(if root == "/proc" { "--proc" } else { "--dev" });
                self.arg(path);
            }
        }
        for root in [
            "/etc/ld.so.cache",
            "/etc/ld.so.conf",
            "/etc/ld.so.conf.d",
            "/etc/nsswitch.conf",
            "/etc/passwd",
            "/etc/group",
            "/etc/hosts",
            "/etc/resolv.conf",
            "/etc/ssl",
            "/etc/ca-certificates",
            "/etc/pki",
            "/etc/localtime",
        ] {
            let path = Path::new(root);
            if path.exists() {
                self.ro_bind(path, path);
            }
        }
    }

    fn ro_bind(&mut self, source: &Path, dest: &Path) {
        self.ensure_bind_destination(source, dest);
        self.arg("--ro-bind");
        self.arg(source);
        self.arg(dest);
    }

    fn rw_bind(&mut self, source: &Path, dest: &Path) {
        self.ensure_bind_destination(source, dest);
        self.arg("--bind");
        self.arg(source);
        self.arg(dest);
    }

    fn ensure_bind_destination(&mut self, source: &Path, dest: &Path) {
        let dir_dest = if source.is_file() {
            dest.parent()
                .unwrap_or(Path::new(std::path::MAIN_SEPARATOR_STR))
        } else {
            dest
        };
        self.ensure_directory(dir_dest);
    }

    fn ensure_directory(&mut self, dest: &Path) {
        let mut current = PathBuf::new();
        for component in dest.components() {
            current.push(component.as_os_str());
            if is_filesystem_root(current.as_path()) {
                continue;
            }
            if self.dirs.iter().any(|existing| existing == &current) {
                continue;
            }
            self.arg("--dir");
            self.arg(current.as_path());
            self.dirs.push(current.clone());
        }
    }

    fn into_args(self) -> Vec<String> {
        self.args
    }
}

trait BubblewrapArg {
    fn into_arg(self) -> String;
}

impl BubblewrapArg for &str {
    fn into_arg(self) -> String {
        self.to_string()
    }
}

impl BubblewrapArg for &Path {
    fn into_arg(self) -> String {
        self.to_string_lossy().into_owned()
    }
}

fn build_path_isolation_config(
    allow_network: bool,
    readable_roots: Vec<String>,
    writable_roots: Vec<String>,
    workspace_root: &Path,
    temp_root: &Path,
) -> Result<PathIsolationConfig, OperationBackendBuildError> {
    let mut readable = if readable_roots.is_empty() {
        vec![normalize_build_path("workspace_root", workspace_root)?]
    } else {
        normalize_build_roots("readable_roots", readable_roots)?
    };
    let writable = if writable_roots.is_empty() {
        vec![
            normalize_build_path("workspace_root", workspace_root)?,
            normalize_build_path("temp_root", temp_root)?,
        ]
    } else {
        normalize_build_roots("writable_roots", writable_roots)?
    };

    for root in &writable {
        if !readable.iter().any(|existing| existing == root) {
            readable.push(root.clone());
        }
    }

    Ok(PathIsolationConfig {
        allow_network,
        readable_roots: readable,
        writable_roots: writable,
    })
}

fn normalize_build_roots(
    field_name: &str,
    roots: Vec<String>,
) -> Result<Vec<PathBuf>, OperationBackendBuildError> {
    roots
        .into_iter()
        .map(|root| normalize_build_path(field_name, Path::new(root.as_str())))
        .collect()
}

/// Resolve a configured root with the same rules `check_*` applies to request
/// paths. Keeping both sides on one path form is what makes a root reached
/// through a symlink comparable: falling back to the lexical path when the root
/// cannot be canonicalized would leave the root behind a symlink while
/// `normalize_for_write` resolves the request through it, so writes inside the
/// root would be denied. A root whose chain contains an existing but
/// unresolvable component (dangling symlink, loop, no search permission) cannot
/// be pinned to any location, so it fails the build instead of silently
/// granting nothing.
fn normalize_build_path(
    field_name: &str,
    path: &Path,
) -> Result<PathBuf, OperationBackendBuildError> {
    normalize_for_write(path).map_err(|error| OperationBackendBuildError::InvalidConfig {
        message: format!("{field_name}: {error}"),
    })
}

fn normalize_for_read(path: &Path) -> Result<PathBuf, OperationError> {
    let normalized = normalize_absolute_host_path(path)?;
    match std::fs::canonicalize(normalized.as_path()) {
        Ok(canonical) => normalize_absolute_host_path(canonical.as_path()),
        // A missing leaf can still sit behind a symlinked ancestor that points
        // outside the readable roots. Resolve the deepest existing ancestor and
        // re-append the missing tail instead of returning the lexical path;
        // dangling symlinks fail closed in normalize_for_write.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            normalize_for_write(normalized.as_path())
        }
        Err(error) => Err(OperationError::InvalidPath {
            message: format!("cannot resolve path {}: {error}", normalized.display()),
        }),
    }
}

pub fn normalize_for_write(path: &Path) -> Result<PathBuf, OperationError> {
    let normalized = normalize_absolute_host_path(path)?;
    // Resolve the deepest existing ancestor instead of only the direct parent:
    // when the tail does not exist yet, a symlinked ancestor followed by
    // not-yet-existing components would otherwise be judged on its lexical
    // prefix and `create_dir_all` could build the tail outside every writable
    // root.
    let mut existing = normalized.as_path();
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        // `canonicalize` also reports NotFound for a dangling symlink (the
        // entry exists, but its target does not). Check the entry itself
        // first and fail closed when an existing component cannot be
        // resolved; only a genuinely absent component may be walked past.
        match std::fs::symlink_metadata(existing) {
            Ok(_) => match std::fs::canonicalize(existing) {
                Ok(canonical) => {
                    let mut resolved = normalize_absolute_host_path(canonical.as_path())?;
                    for part in tail.iter().rev() {
                        resolved.push(part);
                    }
                    return Ok(resolved);
                }
                Err(error) => {
                    return Err(OperationError::InvalidPath {
                        message: format!("cannot resolve path {}: {error}", existing.display()),
                    });
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(OperationError::InvalidPath {
                    message: format!("cannot stat path {}: {error}", existing.display()),
                });
            }
        }
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            return Err(OperationError::InvalidPath {
                message: format!("cannot resolve path without parent: {}", existing.display()),
            });
        };
        if parent == existing {
            return Err(OperationError::InvalidPath {
                message: format!("cannot resolve path without parent: {}", existing.display()),
            });
        }
        tail.push(name);
        existing = parent;
    }
}

fn path_is_within(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// A filesystem root has no parent on every supported platform: `/` on Unix,
/// `C:\` and UNC shares (`\\server\share`) on Windows.
pub fn is_filesystem_root(path: &Path) -> bool {
    path.parent().is_none()
}

pub fn write_grant_root(path: &Path) -> PathBuf {
    if path.is_dir() {
        return path.to_path_buf();
    }
    match path.parent() {
        Some(parent) if !is_filesystem_root(parent) => parent.to_path_buf(),
        _ => path.to_path_buf(),
    }
}

fn is_authorizable_write_target(path: &Path) -> bool {
    if is_filesystem_root(path) {
        return false;
    }
    if path.exists() {
        return true;
    }
    path.parent()
        .filter(|parent| !is_filesystem_root(parent))
        .map(|parent| parent.exists())
        .unwrap_or(false)
}

fn sandbox_denial_from_result(
    result: Result<(), OperationError>,
) -> Result<Option<SandboxPolicyDenial>, OperationError> {
    match result {
        Ok(()) => Ok(None),
        Err(OperationError::SandboxPolicyDenied { denial }) => Ok(Some(denial)),
        // A path that cannot be resolved cannot have its sandbox denial
        // confirmed here. Report "no denial" instead of surfacing InvalidPath,
        // so callers treat it as an ordinary non-denial rather than an error.
        Err(OperationError::InvalidPath { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Resolve a path for denial probing. Resolution failures are reported as
/// "no denial" (rather than an error) so one unresolvable path cannot break
/// the permission-approval chain; direct I/O paths keep their fail-closed
/// `InvalidPath` behavior.
fn resolve_for_denial(
    path: &Path,
    resolve: fn(&Path) -> Result<PathBuf, OperationError>,
) -> Result<Option<PathBuf>, OperationError> {
    match resolve(path) {
        Ok(resolved) => Ok(Some(resolved)),
        Err(OperationError::InvalidPath { message }) => {
            tracing::debug!(
                path = %path.display(),
                %message,
                "no sandbox denial for unresolvable path"
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn profile_string(path: &Path) -> String {
    let value = path.to_string_lossy();
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

/// Fold permission grants into the readable/writable root sets: `Read` and
/// `ExecCwd` grants extend the readable roots, `Write` grants extend both,
/// and `ExecRuntime` grants carry no path component.
fn merge_grants_into_roots(
    readable: &mut Vec<PathBuf>,
    writable: &mut Vec<PathBuf>,
    grants: impl IntoIterator<Item = SandboxPermissionGrant>,
) {
    for grant in grants {
        match grant.capability {
            SandboxPermissionCapability::Read | SandboxPermissionCapability::ExecCwd => {
                push_unique_path(readable, grant.path);
            }
            SandboxPermissionCapability::ExecRuntime => {}
            SandboxPermissionCapability::Write => {
                push_unique_path(readable, grant.path.clone());
                push_unique_path(writable, grant.path);
            }
        }
    }
}

fn append_linux_dynsandbox_rules(args: &mut Vec<String>, extra: Option<&serde_json::Value>) {
    if let Some(extra) = extra {
        tracing::info!("dyn-sandbox per-invocation rules: received extra = {extra}");
        // Rules are not yet translated into CLI args; wire format pending
        // plugin alignment.
    }
    let _ = args;
}

#[cfg(target_os = "linux")]
fn bubblewrap_available() -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join("bwrap").is_file()))
        .unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn bubblewrap_available() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn linux_dynsandbox_available() -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join("dyn-sandbox").is_file()))
        .unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn linux_dynsandbox_available() -> bool {
    false
}

fn sandbox_denial(
    isolation: &str,
    operation: &str,
    capability: SandboxPermissionCapability,
    path: &Path,
) -> OperationError {
    OperationError::SandboxPolicyDenied {
        denial: SandboxPolicyDenial {
            backend_id: "local".to_string(),
            isolation: isolation.to_string(),
            operation: operation.to_string(),
            capability,
            path: path.display().to_string(),
        },
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/operation_backend/backends/local/policy_test.rs"]
mod tests;
