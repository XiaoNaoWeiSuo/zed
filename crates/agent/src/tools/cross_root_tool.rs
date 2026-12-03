use super::{
    EditFileTool, EditFileToolInput, FindPathTool, FindPathToolInput, GrepTool, GrepToolInput,
    ListDirectoryTool, ListDirectoryToolInput, ReadFileTool, ReadFileToolInput, ToolErrorCategory,
    ToolSideEffect, tool_error_json,
};
use crate::{
    AgentTool, Thread, ToolCallEventStream, ToolInput, ToolPermissionDecision,
    decide_permission_for_path, permission_tier::PermissionTier,
};
use action_log::ActionLog;
use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use gpui::{App, AppContext as _, Entity, SharedString, Task, WeakEntity};
use language_model::LanguageModelToolResultContent;
use project::{LocalProjectFlags, Project, trusted_worktrees::TrustedWorktrees};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

/// Search, read, or edit files under an explicitly selected local directory outside the open project, such as a sibling repository referenced by a dependency manifest. Requires Full access and the corresponding tool in the current profile. Use the regular tools for open project roots.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CrossRootToolInput {
    /// Absolute path to the external project directory. Search patterns include this directory's basename as the project root name.
    root: PathBuf,
    operation: CrossRootOperation,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "tool", rename_all = "snake_case")]
enum CrossRootOperation {
    ReadFile(ReadFileToolInput),
    ListDirectory(ListDirectoryToolInput),
    FindPath(FindPathToolInput),
    Grep(GrepToolInput),
    EditFile(EditFileToolInput),
}

impl CrossRootOperation {
    fn name(&self) -> &'static str {
        match self {
            Self::ReadFile(_) => ReadFileTool::NAME,
            Self::ListDirectory(_) => ListDirectoryTool::NAME,
            Self::FindPath(_) => FindPathTool::NAME,
            Self::Grep(_) => GrepTool::NAME,
            Self::EditFile(_) => EditFileTool::NAME,
        }
    }

    fn path(&self) -> Option<&Path> {
        match self {
            Self::ReadFile(input) => Some(Path::new(&input.path)),
            Self::ListDirectory(input) => Some(Path::new(&input.path)),
            Self::EditFile(input) => Some(&input.path),
            Self::FindPath(_) | Self::Grep(_) => None,
        }
    }
}

struct ScopedProject {
    root: PathBuf,
    project: Entity<Project>,
    action_log: Entity<ActionLog>,
}

pub struct CrossRootTool {
    thread: WeakEntity<Thread>,
    scoped_project: futures::lock::Mutex<Option<ScopedProject>>,
}

impl CrossRootTool {
    pub fn new(thread: WeakEntity<Thread>) -> Self {
        Self {
            thread,
            scoped_project: futures::lock::Mutex::new(None),
        }
    }
}

fn error(
    category: ToolErrorCategory,
    message: impl std::fmt::Display,
) -> LanguageModelToolResultContent {
    tool_error_json(
        category,
        message,
        false,
        Vec::new(),
        Some(ToolSideEffect::None),
    )
    .into()
}

fn check_denial(tool: &str, path: &Path, cx: &App) -> Result<(), LanguageModelToolResultContent> {
    match decide_permission_for_path(tool, &path.to_string_lossy(), AgentSettings::get_global(cx)) {
        ToolPermissionDecision::Deny(reason) => {
            Err(error(ToolErrorCategory::PermissionDenied, reason))
        }
        _ => Ok(()),
    }
}

impl AgentTool for CrossRootTool {
    type Input = CrossRootToolInput;
    type Output = LanguageModelToolResultContent;
    const NAME: &'static str = "cross_root";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn allow_in_restricted_mode() -> bool {
        false
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => format!("{} in {}", input.operation.name(), input.root.display()).into(),
            Err(_) => "Access another project root".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|cause| error(ToolErrorCategory::InvalidInput, cause))?;
            if event_stream.permission_tier() != PermissionTier::FullAccess {
                return Err(error(ToolErrorCategory::PermissionDenied, "Cross-root tools require Full access. Add the directory to the workspace to use the regular project tools."));
            }
            let revoked = event_stream.full_access_revoked();
            let operation = async {
                let tool_name = input.operation.name();
                let source_project = self.thread.read_with(cx, |thread, cx| {
                    let enabled_tools = thread.profile_enabled_tools(cx);
                    if !enabled_tools.contains_key(Self::NAME) || !enabled_tools.contains_key(tool_name) {
                        return Err(error(ToolErrorCategory::PermissionDenied, format!("{tool_name} is disabled in this session")));
                    }
                    let source_project = thread.project();
                    let project = source_project.read(cx);
                    if !project.is_local() || project.is_shared() || TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx) {
                        return Err(error(ToolErrorCategory::PermissionDenied, "Cross-root tools require a trusted, local, unshared workspace"));
                    }
                    check_denial(Self::NAME, &input.root, cx)?;
                    Ok(source_project.clone())
                }).map_err(|cause| error(ToolErrorCategory::Unavailable, cause))??;
                if !input.root.is_absolute() || input.root.file_name().is_none() {
                    return Err(error(ToolErrorCategory::InvalidInput, "Supply an absolute project directory, such as /work/talkit"));
                }
                let fs = source_project.read_with(cx, |project, _| project.fs().clone());
                let root = fs.canonicalize(&input.root).await.map_err(|cause| error(ToolErrorCategory::NotFound, cause))?;
                if root.file_name().is_none() || !fs.is_dir(&root).await {
                    return Err(error(ToolErrorCategory::WrongResourceType, "The root must be a project directory"));
                }
                let path = match input.operation.path() {
                    Some(path) => {
                        if path.components().any(|component| !matches!(component, Component::Normal(_) | Component::CurDir)) {
                            return Err(error(ToolErrorCategory::InvalidInput, "Supply a path relative to root without parent components"));
                        }
                        let path = root.join(path);
                        let target = fs.canonicalize(&path).await.map_err(|cause| error(ToolErrorCategory::NotFound, cause))?;
                        if !target.starts_with(&root) {
                            return Err(error(ToolErrorCategory::PermissionDenied, "The path resolves outside the selected root"));
                        }
                        cx.update(|cx| {
                            check_denial(Self::NAME, &path, cx)?;
                            check_denial(tool_name, &path, cx)?;
                            check_denial(Self::NAME, &target, cx)?;
                            check_denial(tool_name, &target, cx)
                        })?;
                        Some(path)
                    }
                    None => None,
                };
                // Sharing the last root avoids repeating its initial scan and keeps
                // consecutive operations on the same buffers and action log.
                let mut scoped_project = self.scoped_project.lock().await;
                cx.update(|cx| {
                    check_denial(Self::NAME, &root, cx)?;
                    check_denial(tool_name, &root, cx)?;
                    let project = source_project.read(cx);
                    if project.find_project_path(&root, cx).is_some() {
                        return Err(error(ToolErrorCategory::InvalidInput, "This directory belongs to an open project root. Use the regular project tools."));
                    }
                    Ok(())
                })?;
                let (project, action_log) = if let Some(scoped) = scoped_project.as_ref().filter(|scoped| scoped.root == root) {
                    (scoped.project.clone(), scoped.action_log.clone())
                } else {
                    let project = cx.update(|cx| -> Result<_, LanguageModelToolResultContent> {
                        let project = source_project.read(cx);
                        let node = project.node_runtime().cloned().ok_or_else(|| error(ToolErrorCategory::Unavailable, "A local project runtime is required"))?;
                        Ok(Project::local_with_context_servers(project.client(), node, project.user_store(), project.languages().clone(), fs, None, LocalProjectFlags { init_worktree_trust: true, watch_global_configs: false }, false, cx))
                    })?;
                    let worktree = project.update(cx, |project, cx| project.create_worktree(&root, true, cx)).await.map_err(|cause| error(ToolErrorCategory::Unavailable, cause))?;
                    let scan = worktree.read_with(cx, |worktree, _| worktree.as_local().map(|worktree| worktree.scan_complete()));
                    if let Some(scan) = scan {
                        scan.await;
                    }
                    let action_log = cx.new(|_| ActionLog::new(project.clone()));
                    *scoped_project = Some(ScopedProject { root, project: project.clone(), action_log: action_log.clone() });
                    (project, action_log)
                };
                let task = cx.update(|cx| match input.operation {
                    CrossRootOperation::ReadFile(mut input) => {
                        input.path = path_string(path)?;
                        invoke(ReadFileTool::new(project, action_log, false), input, event_stream.clone(), cx)
                    }
                    CrossRootOperation::ListDirectory(mut input) => {
                        input.path = path_string(path)?;
                        invoke(ListDirectoryTool::new(project), input, event_stream.clone(), cx)
                    }
                    CrossRootOperation::FindPath(input) => invoke(FindPathTool::new(project), input, event_stream.clone(), cx),
                    CrossRootOperation::Grep(input) => invoke(GrepTool::new(project), input, event_stream.clone(), cx),
                    CrossRootOperation::EditFile(mut input) => {
                        input.path = path.ok_or_else(|| error(ToolErrorCategory::Internal, "Missing edit path"))?;
                        let languages = project.read(cx).languages().clone();
                        invoke(EditFileTool::new(project, self.thread.clone(), action_log, languages), input, event_stream.clone(), cx)
                    }
                })?;
                task.await
            };
            futures::pin_mut!(revoked, operation);
            match futures::future::select(revoked, operation).await {
                futures::future::Either::Left(_) => Err(tool_error_json(ToolErrorCategory::PermissionDenied, "Cross-root access ended because Full access was revoked", false, Vec::new(), Some(ToolSideEffect::Unknown)).into()),
                futures::future::Either::Right((result, _)) => result,
            }
        })
    }
}

fn path_string(path: Option<PathBuf>) -> Result<String, LanguageModelToolResultContent> {
    path.and_then(|path| path.into_os_string().into_string().ok())
        .ok_or_else(|| error(ToolErrorCategory::InvalidInput, "A UTF-8 path is required"))
}

fn invoke<T: AgentTool>(
    tool: T,
    input: T::Input,
    stream: ToolCallEventStream,
    cx: &mut App,
) -> Result<
    Task<Result<LanguageModelToolResultContent, LanguageModelToolResultContent>>,
    LanguageModelToolResultContent,
> {
    let value =
        serde_json::to_value(input).map_err(|cause| error(ToolErrorCategory::Internal, cause))?;
    let task = Arc::new(tool).run(ToolInput::ready(value), stream, cx);
    Ok(cx.spawn(async move |_| task.await.map(Into::into).map_err(Into::into)))
}
