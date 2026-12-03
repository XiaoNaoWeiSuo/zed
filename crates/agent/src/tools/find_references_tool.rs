use std::fmt::Write;
use std::sync::Arc;

use super::symbol_locator::{LocationDisplay, SymbolLocator};
use crate::{
    AgentTool, ToolCallEventStream, ToolErrorCategory, ToolInput, ToolRecovery, ToolSideEffect,
    tool_error_json,
};
use agent_client_protocol::v2::schema as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Finds all references to a symbol across the project using the language server.
///
/// - Returns a paginated list of locations where the symbol is referenced, including file paths, line numbers, and code snippets for each reference.
/// - Use `offset` with the number of references already returned to request the next page.
///
/// Before using this tool, use read_file or grep to find the exact symbol name and line number.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct FindReferencesToolInput {
    /// The symbol to find references of.
    pub symbol: SymbolLocator,
    /// Number of references to skip before returning results. Defaults to 0.
    #[serde(default)]
    pub offset: usize,
    /// Maximum number of references to return. Clamped to 1–100. Defaults to 50.
    #[serde(default = "default_results_per_page")]
    pub results_per_page: usize,
}

const DEFAULT_RESULTS_PER_PAGE: usize = 50;
const MAX_RESULTS_PER_PAGE: usize = 100;

const fn default_results_per_page() -> usize {
    DEFAULT_RESULTS_PER_PAGE
}

fn page_slice<T>(items: &[T], offset: usize, requested_page_size: usize) -> &[T] {
    let start = offset.min(items.len());
    let page_size = requested_page_size.clamp(1, MAX_RESULTS_PER_PAGE);
    let end = start.saturating_add(page_size).min(items.len());
    &items[start..end]
}

pub struct FindReferencesTool {
    project: Entity<Project>,
}

impl FindReferencesTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

impl AgentTool for FindReferencesTool {
    type Input = FindReferencesToolInput;
    type Output = String;

    const NAME: &'static str = "find_references";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Search
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        if let Ok(input) = input {
            let page = input
                .offset
                .checked_div(input.results_per_page.clamp(1, MAX_RESULTS_PER_PAGE))
                .unwrap_or_default()
                .saturating_add(1);
            if page > 1 {
                format!(
                    "Get page {page} of references to `{}`",
                    input.symbol.symbol_name
                )
                .into()
            } else {
                format!("Find references to `{}`", input.symbol.symbol_name).into()
            }
        } else {
            "Find references".into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<String, String>> {
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|error| {
                tool_error_json(
                    ToolErrorCategory::InvalidInput,
                    format!("Failed to receive tool input: {error}"),
                    false,
                    vec![ToolRecovery {
                        tool: "help".into(),
                        arguments: serde_json::json!({ "query": Self::NAME }),
                        reason: "Check this tool's required input fields".into(),
                    }],
                    Some(ToolSideEffect::None),
                )
            })?;

            let resolved = input.symbol.resolve(&project, cx).await.map_err(|error| {
                tool_error_json(
                    ToolErrorCategory::NotFound,
                    error,
                    false,
                    vec![ToolRecovery {
                        tool: "read_file".into(),
                        arguments: serde_json::json!({ "path": input.symbol.file_path }),
                        reason: "Re-read the file to confirm the symbol name and line".into(),
                    }],
                    Some(ToolSideEffect::None),
                )
            })?;

            let references_task = project.update(cx, |project, cx| {
                project.references(&resolved.buffer, resolved.position, cx)
            });

            let references = references_task.await.map_err(|error| {
                tool_error_json(
                    ToolErrorCategory::Unavailable,
                    format!("Find references failed: {error}"),
                    false,
                    vec![],
                    Some(ToolSideEffect::None),
                )
            })?;
            let Some(references) = references else {
                return Err(tool_error_json(
                    ToolErrorCategory::Unavailable,
                    "The language server returned no result; it may still be indexing. Retry once the project finishes loading.",
                    true,
                    vec![],
                    Some(ToolSideEffect::None),
                ));
            };

            if references.is_empty() {
                if !resolved.lsp_ready {
                    return Err(tool_error_json(
                        ToolErrorCategory::Unavailable,
                        "The language server has not finished attaching to this file, so an empty references result is inconclusive. Retry after the project finishes loading.",
                        true,
                        vec![],
                        Some(ToolSideEffect::None),
                    ));
                }
                return Ok(format!(
                    "No references found for '{}'.",
                    input.symbol.symbol_name
                ));
            }

            let total_references = references.len();
            let page_references = page_slice(&references, input.offset, input.results_per_page);

            if page_references.is_empty() {
                return Ok(format!(
                    "No references found in the requested page. Found {total_references} total references to `{}`. Use offset values from 0 through {} to view them.",
                    input.symbol.symbol_name,
                    total_references.saturating_sub(1),
                ));
            }

            let mut output = format!(
                "Found {total_references} total references to `{}`. Showing references {}-{}:\n",
                input.symbol.symbol_name,
                input.offset.saturating_add(1),
                input.offset.saturating_add(page_references.len()),
            );

            for location in page_references {
                let display = location
                    .buffer
                    .read_with(cx, |_, cx| LocationDisplay::from_location(location, cx));
                write!(output, "\n## {display}\n").ok();
            }

            Ok(output)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_pages_are_bounded_and_do_not_overlap() {
        let references = [0, 1, 2, 3, 4];
        assert_eq!(page_slice(&references, 0, 2), &[0, 1]);
        assert_eq!(page_slice(&references, 2, 2), &[2, 3]);
        assert_eq!(page_slice(&references, 4, 2), &[4]);
        assert_eq!(page_slice(&references, usize::MAX, 2), &[] as &[i32]);
        assert_eq!(page_slice(&references, 0, 0), &[0]);
        assert_eq!(page_slice(&references, 0, usize::MAX).len(), 5);
    }

    #[test]
    fn reference_input_defaults_to_a_bounded_page() {
        let input: FindReferencesToolInput = serde_json::from_value(serde_json::json!({
            "symbol": {
                "file_path": "src/main.rs",
                "line": 1,
                "symbol_name": "main"
            }
        }))
        .expect("minimal references input should deserialize");
        assert_eq!(input.offset, 0);
        assert_eq!(input.results_per_page, DEFAULT_RESULTS_PER_PAGE);
    }
}
