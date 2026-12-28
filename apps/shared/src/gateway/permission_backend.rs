use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use agent_contracts::backend::capability::exec::{
    ExecRequest, ExecResult, LineSink, OperationExec,
};
use agent_contracts::backend::capability::export::{ExportFileRequest, OperationExport};
use agent_contracts::backend::capability::filesystem::{
    OperationFileSystem, ReadBytesRequest, TempPathRequest, WriteBytesOutcome, WriteBytesRequest,
};
use agent_contracts::backend::capability::path::OperationPathResolver;
use agent_contracts::backend::capability::search::{
    GlobRequest, GlobResult, GrepRequest, GrepResult, OperationSearch,
};
use agent_contracts::backend::{
    BackendPath, ExportedFileHandle, ExportedFileMeta, ExportedFileReader, OperationBackend,
    OperationBackendCapabilities, OperationError, OperationPermissionControl, PathStat,
    SandboxPermissionCapability, SandboxPermissionGrantId, SandboxPermissionGrantRequest,
    SandboxPermissionScope, SandboxPolicyDenial, SharedExportedFileHandle,
};
use agent_contracts::InteractionHandle;
use agent_types::interaction::{InteractionRequest, InteractionResponse};
use async_trait::async_trait;
use operation_backend::{
    is_filesystem_root, normalize_absolute_host_path, normalize_for_write, write_grant_root,
};

const ALLOW_ONCE: &str = "Allow once";
const ALLOW_SESSION: &str = "Allow for this session";
const ALLOW_SIMILAR_BASH_SESSION_PREFIX: &str = "Allow similar bash commands for ";
const SIMILAR_BASH_RULE_RECORD_FAILURE_NOTICE: &str = "未能记录同类规则，仅本次放行";
const DENY: &str = "Deny";
const MAX_SANDBOX_PERMISSION_RETRIES: usize = 6;

pub(crate) struct PermissionAwareOperationBackend {
    inner: Arc<dyn OperationBackend>,
    files: PermissionAwareFileSystem,
    search: PermissionAwareSearch,
    exec: PermissionAwareExec,
    export: PermissionAwareExport,
}

impl PermissionAwareOperationBackend {
    pub(crate) fn new(
        inner: Arc<dyn OperationBackend>,
        interaction: Arc<dyn InteractionHandle>,
        exec_isolation: Option<&'static str>,
    ) -> Self {
        // Some backends may require an interaction handle;
        // for backends that do not, this operation has no effect.
        inner.attach_interaction(Arc::clone(&interaction));
        let bash_rules = Arc::new(BashSandboxApprovalRules::default());
        Self {
            files: PermissionAwareFileSystem::new(Arc::clone(&inner), Arc::clone(&interaction)),
            search: PermissionAwareSearch::new(Arc::clone(&inner), Arc::clone(&interaction)),
            exec: PermissionAwareExec::new(
                Arc::clone(&inner),
                Arc::clone(&interaction),
                Arc::clone(&bash_rules),
                exec_isolation,
            ),
            export: PermissionAwareExport::new(Arc::clone(&inner), interaction),
            inner,
        }
    }
}

#[async_trait]
impl OperationBackend for PermissionAwareOperationBackend {
    fn backend_id(&self) -> &str {
        self.inner.backend_id()
    }

    fn capabilities(&self) -> OperationBackendCapabilities {
        self.inner.capabilities()
    }

    fn paths(&self) -> &dyn OperationPathResolver {
        self.inner.paths()
    }

    fn files(&self) -> &dyn OperationFileSystem {
        &self.files
    }

    fn search(&self) -> &dyn OperationSearch {
        &self.search
    }

    fn exec(&self) -> &dyn OperationExec {
        &self.exec
    }

    fn export(&self) -> &dyn OperationExport {
        &self.export
    }

    fn attach_interaction(&self, interaction: Arc<dyn InteractionHandle>) {
        self.inner.attach_interaction(interaction);
    }

    fn permission_control(&self) -> Option<&dyn OperationPermissionControl> {
        self.inner.permission_control()
    }

    async fn shutdown(&self) -> Result<(), OperationError> {
        self.inner.shutdown().await
    }
}

struct PermissionAwareFileSystem {
    inner: Arc<dyn OperationBackend>,
    interaction: Arc<dyn InteractionHandle>,
}

impl PermissionAwareFileSystem {
    fn new(inner: Arc<dyn OperationBackend>, interaction: Arc<dyn InteractionHandle>) -> Self {
        Self { inner, interaction }
    }
}

#[async_trait]
impl OperationFileSystem for PermissionAwareFileSystem {
    async fn stat(&self, path: &BackendPath) -> Result<PathStat, OperationError> {
        run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let path = path.clone();
            async move { inner.files().stat(&path).await }
        })
        .await
    }

    async fn read_bytes(&self, request: ReadBytesRequest) -> Result<Vec<u8>, OperationError> {
        run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let request = request.clone();
            async move { inner.files().read_bytes(request).await }
        })
        .await
    }

    async fn write_bytes(
        &self,
        request: WriteBytesRequest,
    ) -> Result<WriteBytesOutcome, OperationError> {
        run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let request = request.clone();
            async move { inner.files().write_bytes(request).await }
        })
        .await
    }

    async fn create_dir_all(&self, path: &BackendPath) -> Result<(), OperationError> {
        run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let path = path.clone();
            async move { inner.files().create_dir_all(&path).await }
        })
        .await
    }

    async fn create_dir_all_with_extra(
        &self,
        path: &BackendPath,
        extra: Option<&serde_json::Value>,
    ) -> Result<(), OperationError> {
        run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let path = path.clone();
            let extra = extra.cloned();
            async move {
                inner
                    .files()
                    .create_dir_all_with_extra(&path, extra.as_ref())
                    .await
            }
        })
        .await
    }

    async fn temp_path(&self, request: TempPathRequest) -> Result<BackendPath, OperationError> {
        run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let request = request.clone();
            async move { inner.files().temp_path(request).await }
        })
        .await
    }
}

struct PermissionAwareSearch {
    inner: Arc<dyn OperationBackend>,
    interaction: Arc<dyn InteractionHandle>,
}

impl PermissionAwareSearch {
    fn new(inner: Arc<dyn OperationBackend>, interaction: Arc<dyn InteractionHandle>) -> Self {
        Self { inner, interaction }
    }
}

#[async_trait]
impl OperationSearch for PermissionAwareSearch {
    async fn glob(&self, request: GlobRequest) -> Result<GlobResult, OperationError> {
        run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let request = request.clone();
            async move { inner.search().glob(request).await }
        })
        .await
    }

    async fn grep(&self, request: GrepRequest) -> Result<GrepResult, OperationError> {
        run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let request = request.clone();
            async move { inner.search().grep(request).await }
        })
        .await
    }
}

struct PermissionAwareExec {
    inner: Arc<dyn OperationBackend>,
    interaction: Arc<dyn InteractionHandle>,
    bash_rules: Arc<BashSandboxApprovalRules>,
    exec_isolation: Option<&'static str>,
}

impl PermissionAwareExec {
    fn new(
        inner: Arc<dyn OperationBackend>,
        interaction: Arc<dyn InteractionHandle>,
        bash_rules: Arc<BashSandboxApprovalRules>,
        exec_isolation: Option<&'static str>,
    ) -> Self {
        Self {
            inner,
            interaction,
            bash_rules,
            exec_isolation,
        }
    }
}

#[async_trait]
impl OperationExec for PermissionAwareExec {
    fn default_shell(&self) -> Option<&str> {
        self.inner.exec().default_shell()
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, OperationError> {
        let mut result = run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let request = request.clone();
            async move { inner.exec().exec(request).await }
        })
        .await?;
        let mut retries = 0;
        loop {
            let denial =
                runtime_exec_denial(&self.inner, self.exec_isolation, &request, &result).await;
            let Some(denial) = denial else {
                break;
            };
            if retries >= MAX_SANDBOX_PERMISSION_RETRIES {
                return Err(OperationError::SandboxPolicyDenied { denial });
            }
            let context = PermissionRequestContext::Bash {
                command: request.command.clone(),
                rules: Arc::clone(&self.bash_rules),
            };
            result = retry_after_permission(
                &self.inner,
                &self.interaction,
                denial,
                Some(&context),
                || {
                    let inner = Arc::clone(&self.inner);
                    let request = request.clone();
                    async move { inner.exec().exec(request).await }
                },
            )
            .await?;
            retries += 1;
        }
        annotate_seatbelt_stderr(&mut result);
        Ok(result)
    }

    async fn exec_streaming(
        &self,
        request: ExecRequest,
        sink: Arc<dyn LineSink>,
    ) -> Result<ExecResult, OperationError> {
        let mut result = self.inner.exec().exec_streaming(request, sink).await?;
        annotate_seatbelt_stderr(&mut result);
        Ok(result)
    }
}

struct PermissionAwareExport {
    inner: Arc<dyn OperationBackend>,
    interaction: Arc<dyn InteractionHandle>,
}

impl PermissionAwareExport {
    fn new(inner: Arc<dyn OperationBackend>, interaction: Arc<dyn InteractionHandle>) -> Self {
        Self { inner, interaction }
    }
}

#[async_trait]
impl OperationExport for PermissionAwareExport {
    async fn export_file(
        &self,
        request: ExportFileRequest,
    ) -> Result<SharedExportedFileHandle, OperationError> {
        let handle = run_with_permission(&self.inner, &self.interaction, || {
            let inner = Arc::clone(&self.inner);
            let request = request.clone();
            async move { inner.export().export_file(request).await }
        })
        .await?;
        Ok(Arc::new(PermissionAwareExportedFileHandle {
            inner_backend: Arc::clone(&self.inner),
            interaction: Arc::clone(&self.interaction),
            inner_handle: handle,
        }))
    }
}

struct PermissionAwareExportedFileHandle {
    inner_backend: Arc<dyn OperationBackend>,
    interaction: Arc<dyn InteractionHandle>,
    inner_handle: SharedExportedFileHandle,
}

#[async_trait]
impl ExportedFileHandle for PermissionAwareExportedFileHandle {
    fn metadata(&self) -> &ExportedFileMeta {
        self.inner_handle.metadata()
    }

    async fn open_read(&self) -> Result<ExportedFileReader, OperationError> {
        run_with_permission(&self.inner_backend, &self.interaction, || {
            let handle = Arc::clone(&self.inner_handle);
            async move { handle.open_read().await }
        })
        .await
    }
}

async fn run_with_permission<T, F, Fut>(
    backend: &Arc<dyn OperationBackend>,
    interaction: &Arc<dyn InteractionHandle>,
    mut operation: F,
) -> Result<T, OperationError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, OperationError>>,
{
    let mut cleanup = PermissionGrantCleanup::default();
    let mut retries = 0;
    loop {
        match operation().await {
            Ok(value) => {
                cleanup.revoke_all();
                return Ok(value);
            }
            Err(OperationError::SandboxPolicyDenied { denial }) => {
                if retries >= MAX_SANDBOX_PERMISSION_RETRIES {
                    cleanup.revoke_all();
                    return Err(OperationError::SandboxPolicyDenied { denial });
                }
                if let Err(error) =
                    grant_after_permission(backend, interaction, &denial, None, None, &mut cleanup)
                        .await
                {
                    cleanup.revoke_all();
                    return Err(error);
                }
                retries += 1;
            }
            Err(error) => {
                cleanup.revoke_all();
                return Err(error);
            }
        }
    }
}

async fn retry_after_permission<T, F, Fut>(
    backend: &Arc<dyn OperationBackend>,
    interaction: &Arc<dyn InteractionHandle>,
    denial: SandboxPolicyDenial,
    context: Option<&PermissionRequestContext>,
    mut operation: F,
) -> Result<T, OperationError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, OperationError>>,
{
    let mut cleanup = PermissionGrantCleanup::default();
    let mut retries = 0;
    let mut current_denial = denial;
    let mut granted_denials: Vec<SandboxPolicyDenial> = Vec::new();
    loop {
        // Remember every denial granted in this retry loop, not just the
        // previous one: a command may touch several paths and only then come
        // back to the first one for write access.
        let previous_denial = granted_denials
            .iter()
            .find(|previous| previous.path == current_denial.path);
        if let Err(error) = grant_after_permission(
            backend,
            interaction,
            &current_denial,
            context,
            previous_denial,
            &mut cleanup,
        )
        .await
        {
            cleanup.revoke_all();
            return Err(error);
        }
        match operation().await {
            Ok(value) => {
                cleanup.revoke_all();
                return Ok(value);
            }
            Err(OperationError::SandboxPolicyDenied { denial }) => {
                if retries >= MAX_SANDBOX_PERMISSION_RETRIES {
                    cleanup.revoke_all();
                    return Err(OperationError::SandboxPolicyDenied { denial });
                }
                granted_denials.push(current_denial);
                current_denial = denial;
                retries += 1;
            }
            Err(error) => {
                cleanup.revoke_all();
                return Err(error);
            }
        }
    }
}

async fn grant_after_permission(
    backend: &Arc<dyn OperationBackend>,
    interaction: &Arc<dyn InteractionHandle>,
    denial: &SandboxPolicyDenial,
    context: Option<&PermissionRequestContext>,
    previous_denial: Option<&SandboxPolicyDenial>,
    cleanup: &mut PermissionGrantCleanup,
) -> Result<(), OperationError> {
    let evaluation = evaluate_permission_context(context, denial).await;
    let scope = if evaluation.auto_approved {
        SandboxPermissionScope::Once
    } else {
        match tool::current_sandbox_permission_scope() {
            Some(scope) => scope,
            None => {
                match request_permission(
                    interaction,
                    denial,
                    context,
                    previous_denial,
                    evaluation.similar_rule,
                )
                .await?
                {
                    PermissionDecision::Grant(scope) => {
                        let _ = tool::approve_current_sandbox_permission(scope);
                        scope
                    }
                    PermissionDecision::AllowSimilarBashForSession(rule) => {
                        add_similar_bash_rule(context, rule);
                        SandboxPermissionScope::Once
                    }
                }
            }
        }
    };
    let grant_scope = if denial.capability == SandboxPermissionCapability::ExecRuntime {
        SandboxPermissionScope::Once
    } else {
        scope
    };
    let Some(control) = backend.permission_control() else {
        return Err(OperationError::SandboxPolicyDenied {
            denial: denial.clone(),
        });
    };
    let grant_id = control.grant(SandboxPermissionGrantRequest {
        denial: denial.clone(),
        scope: grant_scope,
    })?;
    if grant_scope == SandboxPermissionScope::Once
        && !tool::register_once_sandbox_grant(Arc::clone(backend), grant_id)
    {
        cleanup.add(Arc::clone(backend), grant_id);
    }
    Ok(())
}

enum PermissionRequestContext {
    Bash {
        command: String,
        rules: Arc<BashSandboxApprovalRules>,
    },
}

enum PermissionDecision {
    Grant(SandboxPermissionScope),
    AllowSimilarBashForSession(BashSandboxApprovalRule),
}

#[derive(Default)]
struct BashSandboxApprovalRules {
    rules: Mutex<Vec<BashSandboxApprovalRule>>,
}

#[derive(Default)]
struct PermissionEvaluation {
    auto_approved: bool,
    similar_rule: Option<BashSandboxApprovalRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BashSandboxApprovalRule {
    command_prefix: String,
    granted_root: PathBuf,
    /// Capability the operator actually approved. A rule must never widen
    /// itself to another capability: approving read access for a directory
    /// says nothing about writing in it, and the interactive prompt asks
    /// separately when a command needs both.
    capability: SandboxPermissionCapability,
}

impl BashSandboxApprovalRules {
    fn add(&self, rule: BashSandboxApprovalRule) -> bool {
        let Ok(mut rules) = self.rules.lock() else {
            return false;
        };
        if !rules.iter().any(|existing| existing == &rule) {
            rules.push(rule);
        }
        true
    }

    fn matches(&self, command: &str, denial: &SandboxPolicyDenial) -> bool {
        if denial.capability == SandboxPermissionCapability::ExecRuntime {
            return false;
        }
        let Some(path) = denial_grant_path(denial.path.as_str()) else {
            return false;
        };
        self.matches_normalized(command, denial.capability, path.as_path())
    }

    fn matches_normalized(
        &self,
        command: &str,
        capability: SandboxPermissionCapability,
        path: &Path,
    ) -> bool {
        self.rules
            .lock()
            .map(|rules| {
                rules.iter().any(|rule| {
                    rule.capability == capability
                        && command.starts_with(rule.command_prefix.as_str())
                        && path_is_within(path, rule.granted_root.as_path())
                })
            })
            .unwrap_or(false)
    }

    /// Normalize the denial once and derive both the auto-approval decision and
    /// the candidate rule offered to the operator from that single result.
    fn evaluate(&self, command: &str, denial: &SandboxPolicyDenial) -> PermissionEvaluation {
        let path = denial_grant_path(denial.path.as_str());
        let auto_approved = path
            .as_deref()
            .map(|path| self.matches_normalized(command, denial.capability, path))
            .unwrap_or(false);
        let similar_rule = path.as_deref().and_then(|path| {
            BashSandboxApprovalRule::from_denial_with_normalized_path(command, denial, path)
        });
        PermissionEvaluation {
            auto_approved,
            similar_rule,
        }
    }
}

/// Resolve the denied path through the policy-side normalizer and reject a
/// symlink jump: the prompt shows `denial.path`, so a grant root that resolves
/// elsewhere would authorize more than the operator agreed to.
fn denial_grant_path(raw: &str) -> Option<PathBuf> {
    let path = Path::new(raw);
    let lexical = normalize_absolute_host_path(path).ok()?;
    let resolved = normalize_for_write(path).ok()?;
    if resolved != lexical {
        return None;
    }
    Some(resolved)
}

/// The root of a "similar bash commands for this path" rule. Root itself is
/// never offerable (it would auto-approve every absolute path). Otherwise use
/// the same grant-root policy as the local sandbox: directories grant
/// themselves, files grant their parent, and a top-level file grants itself
/// instead of `/`. A not-yet-created path has no directory bit in the denial;
/// like the policy layer it uses the parent, while a root parent still falls
/// back to the path itself.
fn bash_grant_root(path: &Path) -> Option<PathBuf> {
    if is_filesystem_root(path) {
        return None;
    }
    Some(write_grant_root(path))
}

impl BashSandboxApprovalRule {
    fn from_denial(command: &str, denial: &SandboxPolicyDenial) -> Option<Self> {
        let path = denial_grant_path(denial.path.as_str())?;
        Self::from_denial_with_normalized_path(command, denial, path.as_path())
    }

    fn from_denial_with_normalized_path(
        command: &str,
        denial: &SandboxPolicyDenial,
        path: &Path,
    ) -> Option<Self> {
        if denial.capability == SandboxPermissionCapability::ExecRuntime {
            return None;
        }
        let command_prefix = bash_command_prefix_for_denial(command, denial.path.as_str())?;
        let granted_root = bash_grant_root(path)?;
        Some(Self {
            command_prefix,
            granted_root,
            capability: denial.capability,
        })
    }
}

async fn evaluate_permission_context(
    context: Option<&PermissionRequestContext>,
    denial: &SandboxPolicyDenial,
) -> PermissionEvaluation {
    match context {
        Some(PermissionRequestContext::Bash { command, rules }) => {
            let command = command.clone();
            let rules = Arc::clone(rules);
            let denial = denial.clone();
            match tokio::task::spawn_blocking(move || rules.evaluate(&command, &denial)).await {
                Ok(evaluation) => evaluation,
                Err(error) => {
                    tracing::warn!("permission evaluation blocked task failed: {error}");
                    PermissionEvaluation::default()
                }
            }
        }
        None => PermissionEvaluation::default(),
    }
}

async fn request_permission(
    interaction: &Arc<dyn InteractionHandle>,
    denial: &SandboxPolicyDenial,
    context: Option<&PermissionRequestContext>,
    previous_denial: Option<&SandboxPolicyDenial>,
    similar_rule: Option<BashSandboxApprovalRule>,
) -> Result<PermissionDecision, OperationError> {
    let similar_label = similar_rule.as_ref().map(similar_bash_option_label);
    let response = interaction
        .ask(&InteractionRequest::Choice {
            prompt: permission_prompt(denial, context, previous_denial, similar_rule.as_ref()),
            options: permission_options(denial, similar_rule.as_ref()),
            allow_custom_input: false,
            source: None,
        })
        .await;

    match response {
        InteractionResponse::Choice { value: Some(value) } if value == ALLOW_ONCE => {
            Ok(PermissionDecision::Grant(SandboxPermissionScope::Once))
        }
        InteractionResponse::Choice { value: Some(value) }
            if value == ALLOW_SESSION
                && denial.capability != SandboxPermissionCapability::ExecRuntime =>
        {
            Ok(PermissionDecision::Grant(SandboxPermissionScope::Session))
        }
        InteractionResponse::Choice { value: Some(value) }
            if similar_label.as_deref() == Some(value.as_str()) =>
        {
            match similar_rule {
                Some(rule) => Ok(PermissionDecision::AllowSimilarBashForSession(rule)),
                None => Err(OperationError::SandboxPolicyDenied {
                    denial: denial.clone(),
                }),
            }
        }
        _ => Err(OperationError::SandboxPolicyDenied {
            denial: denial.clone(),
        }),
    }
}

fn permission_prompt(
    denial: &SandboxPolicyDenial,
    context: Option<&PermissionRequestContext>,
    previous_denial: Option<&SandboxPolicyDenial>,
    similar_rule: Option<&BashSandboxApprovalRule>,
) -> String {
    let tool_name = tool::current_tool_name().unwrap_or_else(|| denial.operation.clone());
    let isolation = isolation_display_name(denial.isolation.as_str());
    let mut prompt = if let Some(PermissionRequestContext::Bash { command, .. }) = context {
        format!(
            "{isolation} blocked {tool_name}\n\nCommand:\n{command}\n\nBlocked operation: {} {}\n{}",
            denial.capability, denial.operation, denial.path
        )
    } else {
        format!(
            "{isolation} blocked {tool_name}\n\nAllow this tool call to continue with additional sandbox permissions?\nBlocked operation: {} {}\n{}",
            denial.capability, denial.operation, denial.path
        )
    };
    // A command can need read access first and write access after the read
    // grant; say why the same path is being asked about again instead of
    // showing two unrelated-looking prompts.
    if let Some(previous) = previous_denial {
        if previous.path == denial.path && previous.capability != denial.capability {
            prompt.push_str(&format!(
                "\n\nNote: {} access to this path was already granted; this request adds {} access.",
                previous.capability, denial.capability
            ));
        }
    }
    if let Some(rule) = similar_rule {
        prompt.push_str(&format!(
            "\n\nSimilar bash commands would cover: {}",
            rule.granted_root.display()
        ));
    }
    prompt
}

fn permission_options(
    denial: &SandboxPolicyDenial,
    similar_rule: Option<&BashSandboxApprovalRule>,
) -> Vec<String> {
    if denial.capability == SandboxPermissionCapability::ExecRuntime {
        return vec![ALLOW_ONCE.to_string(), DENY.to_string()];
    }
    let mut options = vec![ALLOW_ONCE.to_string(), ALLOW_SESSION.to_string()];
    if let Some(rule) = similar_rule {
        options.push(similar_bash_option_label(rule));
    }
    options.push(DENY.to_string());
    options
}

fn similar_bash_option_label(rule: &BashSandboxApprovalRule) -> String {
    format!(
        "{ALLOW_SIMILAR_BASH_SESSION_PREFIX}{}",
        rule.granted_root.display()
    )
}

fn similar_bash_rule_record_failure_notice() -> &'static str {
    SIMILAR_BASH_RULE_RECORD_FAILURE_NOTICE
}

fn add_similar_bash_rule(
    context: Option<&PermissionRequestContext>,
    rule: BashSandboxApprovalRule,
) -> bool {
    let recorded = match context {
        Some(PermissionRequestContext::Bash { rules, .. }) => rules.add(rule),
        None => false,
    };
    if !recorded {
        tracing::warn!("{SIMILAR_BASH_RULE_RECORD_FAILURE_NOTICE}");
    }
    recorded
}

fn bash_command_prefix_for_denial(command: &str, denied_path: &str) -> Option<String> {
    if let Some(index) = command.find(denied_path) {
        let prefix = command[..index].to_string();
        if !prefix.trim().is_empty() {
            return Some(prefix);
        }
    }
    let trimmed = command.trim_start();
    let first_len = trimmed
        .char_indices()
        .find_map(|(index, ch)| ch.is_whitespace().then_some(index))
        .unwrap_or(trimmed.len());
    if first_len == 0 {
        return None;
    }
    let leading_len = command.len() - trimmed.len();
    let end = leading_len + first_len;
    let mut prefix = command[..end].to_string();
    prefix.push(' ');
    Some(prefix)
}

fn path_is_within(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

#[derive(Default)]
struct PermissionGrantCleanup {
    once_grants: Vec<(Arc<dyn OperationBackend>, SandboxPermissionGrantId)>,
}

impl PermissionGrantCleanup {
    fn add(&mut self, backend: Arc<dyn OperationBackend>, id: SandboxPermissionGrantId) {
        self.once_grants.push((backend, id));
    }

    fn revoke_all(&mut self) {
        for (backend, id) in self.once_grants.drain(..) {
            if let Some(control) = backend.permission_control() {
                let _ = control.revoke(id);
            }
        }
    }
}

fn annotate_seatbelt_stderr(result: &mut ExecResult) {
    let stderr = String::from_utf8_lossy(result.stderr.as_slice());
    if !stderr.contains("Operation not permitted") && !stderr.contains("operation not permitted") {
        return;
    }
    let prefix = b"Command failed because the local sandbox blocked an operation.\n";
    if result.stderr.starts_with(prefix) {
        return;
    }
    let mut annotated = prefix.to_vec();
    annotated.extend_from_slice(result.stderr.as_slice());
    result.stderr = annotated;
}

fn isolation_display_name(isolation: &str) -> &'static str {
    match isolation {
        "macos_seatbelt" => "macOS Seatbelt",
        "linux_bubblewrap" => "Linux Bubblewrap",
        "linux_dynsandbox" => "Dynamic Sandbox",
        _ => "Local sandbox",
    }
}

async fn runtime_exec_denial(
    backend: &Arc<dyn OperationBackend>,
    exec_isolation: Option<&str>,
    request: &ExecRequest,
    result: &ExecResult,
) -> Option<SandboxPolicyDenial> {
    match exec_isolation {
        Some("macos_seatbelt") => runtime_seatbelt_denial(result).or_else(|| {
            is_silent_seatbelt_exec_denial(result)
                .then(|| silent_runtime_denial(backend.backend_id()))
        }),
        Some("linux_bubblewrap") => {
            if let Some(denial) = runtime_bubblewrap_denial(
                backend.permission_control(),
                request.command.as_str(),
                result,
            ) {
                return Some(denial);
            }
            runtime_bubblewrap_denial_probed(backend, request, result).await
        }
        Some("linux_dynsandbox") => runtime_linux_dynsandbox_denial(
            backend.permission_control(),
            request.command.as_str(),
            result,
        ),
        _ => None,
    }
}

fn runtime_seatbelt_denial(result: &ExecResult) -> Option<SandboxPolicyDenial> {
    let stderr = String::from_utf8_lossy(result.stderr.as_slice());
    let path = denied_path_from_stderr(stderr.as_ref())?;
    // Seatbelt reports the path exactly as the command spelled it, which can
    // contain symlinked ancestors (e.g. macOS `/tmp` -> `/private/tmp`). Grant
    // now requires a canonical denial path, so normalize before publishing the
    // denial instead of failing the approval later.
    let path = normalize_for_write(Path::new(path.as_str()))
        .map(|normalized| normalized.to_string_lossy().into_owned())
        .unwrap_or(path);
    Some(SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "macos_seatbelt".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Write,
        path,
    })
}

fn silent_runtime_denial(backend_id: &str) -> SandboxPolicyDenial {
    SandboxPolicyDenial {
        backend_id: backend_id.to_string(),
        isolation: "macos_seatbelt".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::ExecRuntime,
        path: "<runtime path not reported by macOS Seatbelt>".to_string(),
    }
}

fn runtime_linux_dynsandbox_denial(
    control: Option<&dyn OperationPermissionControl>,
    command: &str,
    result: &ExecResult,
) -> Option<SandboxPolicyDenial> {
    // dyn-sandbox mount-class denials reuse bwrap-style post-hoc parsing;
    // landlock denials are handled in-process via AUTH_REQ streaming.
    //
    // The locale-independent probe is intentionally bubblewrap-only. Under
    // dyn-sandbox every exec carries the AUTH stdin channel, so probing with
    // `test ...` would raise a second AUTH_REQ for the probe command itself
    // (and, after a DENY, ask for the original path yet again). Landlock
    // denials never depend on stderr text, so the probe is not needed here.
    runtime_bubblewrap_denial(control, command, result)
}

fn runtime_bubblewrap_denial(
    control: Option<&dyn OperationPermissionControl>,
    command: &str,
    result: &ExecResult,
) -> Option<SandboxPolicyDenial> {
    if result.exit_code == Some(0) || result.timed_out {
        return None;
    }
    let control = control?;
    let stderr = String::from_utf8_lossy(result.stderr.as_slice());
    for candidate in bubblewrap_path_candidates_from_stderr(stderr.as_ref(), command) {
        let path = BackendPath::from_raw(candidate.path);
        match control.sandbox_denial_for_path(&path, candidate.capability, "bash") {
            Ok(Some(denial)) => return Some(denial),
            Ok(None) => {}
            Err(_) => {}
        }
    }
    None
}

/// Locale-independent fallback for bubblewrap denials.
///
/// [`runtime_bubblewrap_denial`] matches the English libc/bwrap wording
/// ("No such file or directory", "Read-only file system"). On a localized
/// system (e.g. `LANG=zh_CN.UTF-8`) the sandboxed process reports
/// "没有那个文件或目录", the text match misses, and the permission retry
/// never runs: a denied read surfaces as a plain command failure.
///
/// This fallback ignores the message wording. It collects the absolute paths
/// the failed command printed on stderr (paths stay ASCII inside localized
/// messages), keeps only those the command itself references and that exist on
/// the host and that the sandbox policy says require permission, and then
/// probes the path *inside* the sandbox with `test -r` / `test -w`. A denial is
/// reported only when the sandbox really cannot reach the path, so an
/// unrelated failure that merely prints a path does not trigger a permission
/// prompt.
const MAX_DENIAL_PROBE_PATHS: usize = 8;
const DENIAL_PROBE_TIMEOUT_MS: u64 = 2_000;
/// Total wall-clock budget for the fallback probes. A failed command must not
/// pay an unbounded series of sandbox spawns (up to 8 paths x 2 capabilities).
const DENIAL_PROBE_BUDGET_MS: u64 = 3_000;

const READ_THEN_WRITE: &[SandboxPermissionCapability] = &[
    SandboxPermissionCapability::Read,
    SandboxPermissionCapability::Write,
];
const WRITE_THEN_READ: &[SandboxPermissionCapability] = &[
    SandboxPermissionCapability::Write,
    SandboxPermissionCapability::Read,
];

/// Capabilities worth probing for one path candidate.
///
/// A read command that names a path missing on the host cannot have been
/// blocked by a sandbox write denial; probing the parent directory would pop a
/// semantically wrong "allow write" prompt for e.g. `cat /protected/missing`.
fn probe_capabilities(
    capability: SandboxPermissionCapability,
    exists: bool,
) -> &'static [SandboxPermissionCapability] {
    match (capability, exists) {
        (SandboxPermissionCapability::Read, false) => &[],
        (SandboxPermissionCapability::Read, true) => READ_THEN_WRITE,
        (SandboxPermissionCapability::Write, _) => WRITE_THEN_READ,
        _ => &[],
    }
}

async fn runtime_bubblewrap_denial_probed(
    backend: &Arc<dyn OperationBackend>,
    request: &ExecRequest,
    result: &ExecResult,
) -> Option<SandboxPolicyDenial> {
    if result.exit_code == Some(0) || result.timed_out {
        return None;
    }
    let control = backend.permission_control()?;
    let stderr = String::from_utf8_lossy(result.stderr.as_slice());
    let command = request.command.as_str();
    let mut candidates: Vec<RuntimePathCandidate> = Vec::new();
    for line in stderr.lines() {
        for path in absolute_paths_from_text(line) {
            // A path that merely shows up in an unrelated failure's output
            // (e.g. `git commit` reporting a config file it could not read)
            // must not trigger a permission prompt. Only probe what the
            // command itself references.
            if !command_mentions_path(command, path.as_str()) {
                continue;
            }
            let capability = infer_bubblewrap_path_capability(line, command, path.as_str());
            if candidates.iter().any(|candidate: &RuntimePathCandidate| {
                candidate.path == path && candidate.capability == capability
            }) {
                continue;
            }
            candidates.push(RuntimePathCandidate { path, capability });
        }
    }
    candidates.truncate(MAX_DENIAL_PROBE_PATHS);
    let probe_deadline =
        tokio::time::Instant::now() + Duration::from_millis(DENIAL_PROBE_BUDGET_MS);

    for candidate in candidates {
        let path = candidate.path.as_str();
        let exists = Path::new(path).exists();
        // Probe the capability the command implies first, so a write-only
        // command (redirect, tee, touch, ...) does not pop a read prompt.
        for &capability in probe_capabilities(candidate.capability, exists) {
            let probe_path = match capability {
                SandboxPermissionCapability::Read if exists => Some(path),
                SandboxPermissionCapability::Read => None,
                SandboxPermissionCapability::Write if exists => Some(path),
                // Writing may create a new entry, so probe the parent
                // directory when the target itself does not exist yet.
                SandboxPermissionCapability::Write => Path::new(path)
                    .parent()
                    .filter(|parent| parent.exists())
                    .and_then(|parent| parent.to_str()),
                _ => None,
            };
            let Some(probe_path) = probe_path else {
                continue;
            };
            if tokio::time::Instant::now() >= probe_deadline {
                // Out of budget: report no denial rather than risk a long
                // tail of sandbox spawns on the command-failure path.
                return None;
            }
            if let Some(denial) =
                probed_denial(backend, request, control, path, probe_path, capability).await
            {
                return Some(denial);
            }
        }
    }
    None
}

/// Host-side precheck for the probe fallback.
///
/// A path that the host itself cannot access was not blocked by the sandbox
/// boundary: granting access only bind-mounts the path and the DAC check keeps
/// failing, so the user would get one or two useless prompts. `faccessat`
/// checks the effective uid/gid, matching the sandboxed child.
#[cfg(unix)]
fn host_can_access(path: &str, capability: SandboxPermissionCapability) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let mode = match capability {
        SandboxPermissionCapability::Read => libc::R_OK,
        SandboxPermissionCapability::Write => libc::W_OK,
        _ => return true,
    };
    let Ok(path) = CString::new(Path::new(path).as_os_str().as_bytes()) else {
        return true;
    };
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), mode, libc::AT_EACCESS) };
    // `access(2)` is the portable fallback: this process is not setuid, so
    // real and effective ids are the same.
    #[cfg(not(target_os = "linux"))]
    let rc = unsafe { libc::access(path.as_ptr(), mode) };
    if rc == 0 {
        return true;
    }
    let errno = std::io::Error::last_os_error().raw_os_error();
    // Only a permission error proves the host itself denies access. Missing
    // paths and other errors are handled conservatively (keep probing).
    !matches!(errno, Some(libc::EACCES) | Some(libc::EPERM))
}

#[cfg(not(unix))]
fn host_can_access(_path: &str, _capability: SandboxPermissionCapability) -> bool {
    true
}

/// Returns the denial for `path` when the policy requires permission for
/// `capability` and the sandbox cannot reach `probe_path` either.
async fn probed_denial(
    backend: &Arc<dyn OperationBackend>,
    request: &ExecRequest,
    control: &dyn OperationPermissionControl,
    path: &str,
    probe_path: &str,
    capability: SandboxPermissionCapability,
) -> Option<SandboxPolicyDenial> {
    let candidate = BackendPath::from_raw(path.to_string());
    let Ok(Some(denial)) = control.sandbox_denial_for_path(&candidate, capability, "bash") else {
        return None;
    };
    // If the host cannot access the path either, a sandbox grant cannot make
    // the command succeed; this is a host DAC failure, not a sandbox denial.
    if !host_can_access(probe_path, capability) {
        return None;
    }
    if sandbox_reaches_path(backend, request, probe_path, capability).await {
        return None;
    }
    Some(denial)
}

async fn sandbox_reaches_path(
    backend: &Arc<dyn OperationBackend>,
    request: &ExecRequest,
    path: &str,
    capability: SandboxPermissionCapability,
) -> bool {
    let flag = match capability {
        // `-r` (not `-e`) checks the access the command actually needs: a
        // path can be visible in the sandbox yet still unreadable.
        SandboxPermissionCapability::Read => "-r",
        SandboxPermissionCapability::Write => "-w",
        _ => return true,
    };
    let probe = ExecRequest {
        command: format!("test {flag} {}", quote_shell_arg(path)),
        args: Vec::new(),
        // `request.shell` may be `None` for argv-form requests, in which case
        // the whole probe string would be treated as the program name and the
        // probe could never run. Use the backend's configured shell, with a
        // POSIX fallback, so the probe is shell-parsed in every case.
        shell: Some(
            backend
                .exec()
                .default_shell()
                .unwrap_or("/bin/sh")
                .to_string(),
        ),
        cwd: request.cwd.clone(),
        timeout_ms: Some(DENIAL_PROBE_TIMEOUT_MS),
        ..Default::default()
    };
    let outcome = backend.exec().exec(probe).await;
    // `test -r/-w` returns 1 for "not reachable". Any other status means the
    // probe itself could not run (missing shell, quoting error, ...); treat
    // that as "unknown" and never claim a denial from it.
    match outcome {
        Ok(result) => match result.exit_code {
            Some(0) => true,
            Some(1) => false,
            _ => true,
        },
        Err(_) => true,
    }
}

fn quote_shell_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Whether the command text references `path` literally (quoted or not).
fn command_mentions_path(command: &str, path: &str) -> bool {
    command.contains(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimePathCandidate {
    path: String,
    capability: SandboxPermissionCapability,
}

fn bubblewrap_path_candidates_from_stderr(
    stderr: &str,
    command: &str,
) -> Vec<RuntimePathCandidate> {
    let mut candidates = Vec::new();
    for line in stderr.lines() {
        if !is_bubblewrap_path_boundary_line(line) {
            continue;
        }
        for path in absolute_paths_from_text(line) {
            let capability = infer_bubblewrap_path_capability(line, command, path.as_str());
            if !candidates.iter().any(|candidate: &RuntimePathCandidate| {
                candidate.path == path && candidate.capability == capability
            }) {
                candidates.push(RuntimePathCandidate { path, capability });
            }
        }
    }
    candidates
}

fn is_bubblewrap_path_boundary_line(line: &str) -> bool {
    line.contains("No such file or directory") || line.contains("Read-only file system")
}

fn infer_bubblewrap_path_capability(
    line: &str,
    command: &str,
    path: &str,
) -> SandboxPermissionCapability {
    let lower = line.to_ascii_lowercase();
    if lower.contains("read-only file system")
        || lower.contains("cannot create")
        || lower.contains("cannot touch")
        || lower.contains("cannot remove")
        || lower.contains("cannot move")
        || command_redirects_to_path(command, path)
        || stderr_write_program_targets_path(line, path)
    {
        SandboxPermissionCapability::Write
    } else {
        SandboxPermissionCapability::Read
    }
}

fn command_redirects_to_path(command: &str, path: &str) -> bool {
    let Some(index) = command.find(path) else {
        return false;
    };
    command[..index].trim_end().ends_with('>')
}

fn stderr_write_program_targets_path(line: &str, path: &str) -> bool {
    if !line.contains(path) {
        return false;
    }
    let command_name = line
        .split(':')
        .next()
        .unwrap_or_default()
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    matches!(
        command_name,
        "chmod"
            | "chown"
            | "cp"
            | "dd"
            | "install"
            | "ln"
            | "mkdir"
            | "mv"
            | "patch"
            | "rm"
            | "rmdir"
            | "rsync"
            | "shred"
            | "tee"
            | "touch"
            | "truncate"
    )
}

fn absolute_paths_from_text(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let quoted_paths = quoted_absolute_paths(text);
    for path in quoted_paths {
        push_unique_path_string(&mut paths, path);
    }
    if !paths.is_empty() {
        return paths;
    }

    let mut start = None;
    for (index, ch) in text.char_indices() {
        if start.is_none() {
            if ch == '/' {
                start = Some(index);
            }
            continue;
        }
        if is_unquoted_path_delimiter(ch) {
            if let Some(path) = clean_denied_path_candidate(&text[start.unwrap()..index]) {
                push_unique_path_string(&mut paths, path);
            }
            start = None;
        }
    }
    if let Some(index) = start {
        if let Some(path) = clean_denied_path_candidate(&text[index..]) {
            push_unique_path_string(&mut paths, path);
        }
    }
    paths
}

fn quoted_absolute_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for (open, close) in [('"', '"'), ('\'', '\''), ('`', '`'), ('‘', '’'), ('“', '”')] {
        let mut rest = text;
        while let Some(open_index) = rest.find(open) {
            let after_open = &rest[open_index + open.len_utf8()..];
            let Some(close_index) = after_open.find(close) else {
                break;
            };
            if let Some(path) = clean_denied_path_candidate(&after_open[..close_index]) {
                push_unique_path_string(&mut paths, path);
            }
            rest = &after_open[close_index + close.len_utf8()..];
        }
    }
    paths
}

fn is_unquoted_path_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ':' | '"' | '\'' | '`' | '‘' | '’' | '“' | '”' | '<' | '>' | '|'
        )
}

fn push_unique_path_string(paths: &mut Vec<String>, path: String) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

fn denied_path_from_stderr(stderr: &str) -> Option<String> {
    stderr.lines().find_map(denied_path_from_stderr_line)
}

fn denied_path_from_stderr_line(line: &str) -> Option<String> {
    let marker = if line.contains("Operation not permitted") {
        "Operation not permitted"
    } else if line.contains("operation not permitted") {
        "operation not permitted"
    } else {
        return None;
    };
    let before_marker = line.split(marker).next()?.trim();
    let before_marker = before_marker.trim_end_matches(':').trim();
    let candidate = before_marker
        .rsplit(": ")
        .find_map(clean_denied_path_candidate)?;
    if candidate.starts_with('/') {
        Some(candidate)
    } else {
        None
    }
}

fn clean_denied_path_candidate(value: &str) -> Option<String> {
    let candidate = value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim_matches('`')
        .trim_matches('‘')
        .trim_matches('’')
        .trim_matches('“')
        .trim_matches('”')
        .trim_end_matches(':')
        .trim_end_matches(',')
        .trim_end_matches(';')
        .trim();
    if candidate.starts_with('/') && candidate != "/" {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn is_silent_seatbelt_exec_denial(result: &ExecResult) -> bool {
    result.exit_code.is_none()
        && !result.timed_out
        && result.stdout.is_empty()
        && result.stderr.is_empty()
}

#[cfg(test)]
#[path = "../../../../tests/unit/shared/gateway/permission_backend_test.rs"]
mod tests;
