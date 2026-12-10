//! Built-in tool implementations for AJ.
//!
//! Tools implement [`aj_agent::tool::ToolDefinition`] and convert into
//! the type-erased [`aj_agent::tool::ErasedToolDefinition`] for storage
//! in the agent's heterogeneous tool collection. The agent drives them
//! directly.
//!
//! Rendering of [`aj_agent::tool::ToolDetails`] payloads onto a
//! terminal lives in the binary. A tool's result reaches it in the
//! entry of the stored tool-result message, and its progress in
//! [`AgentEvent::ToolExecutionUpdate`](aj_agent::events::AgentEvent::ToolExecutionUpdate).
//! Terminal rendering stays outside this crate. Model-facing notification
//! presentation belongs to the originating tool.

pub mod image;
pub mod path;
/// Test-only [`aj_agent::tool::ToolContext`] doubles for exercising tools
/// without a live agent runtime. Gated behind `cfg(test)` plus the `testing`
/// feature so it never ships in the production public API. Other crates'
/// tests opt in via `aj-tools = { features = ["testing"] }` in dev-deps.
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tools;
pub mod truncate;

pub use aj_agent::sanitize_terminal_output;

use std::path::PathBuf;

use aj_agent::tool::ErasedToolDefinition;

pub use tools::agent::AgentTool;
pub use tools::apply_patch::ApplyPatchTool;
pub use tools::bash::BashTool;
pub use tools::edit_file::EditFileTool;
pub use tools::goal::{CreateGoalTool, GetGoalTool, UpdateGoalTool};
pub use tools::oracle::OracleTool;
pub use tools::read_file::ReadFileTool;
pub use tools::task::TaskStopTool;
pub use tools::wait::WaitTool;
pub use tools::write_file::WriteFileTool;

/// Optional user-facing description supplied with a tool call. Tools that
/// accept this field use it for the same purpose, independent of execution.
/// Whitespace-only descriptions are absent.
pub fn call_description(args: &serde_json::Value) -> Option<&str> {
    args.get("description")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !sanitize_terminal_output(text).trim().is_empty())
}

/// Describe a call without executing it or requiring its tool to be enabled.
/// Prefer its description, then its task label, then a builtin-specific
/// fallback. Unknown tools use their name. Layout and sanitization belong to
/// the consumer, so the returned label can contain multiple lines.
pub fn call_label<'a>(
    name: &'a str,
    args: &'a serde_json::Value,
    task_label: Option<&'a str>,
) -> &'a str {
    call_description(args)
        .or_else(|| task_label.filter(|text| !sanitize_terminal_output(text).trim().is_empty()))
        .or_else(|| match name {
            BashTool::NAME => BashTool::call_label(args)
                .filter(|text| !sanitize_terminal_output(text).trim().is_empty()),
            _ => None,
        })
        .unwrap_or(name)
}

/// Present stored notifications for model input, independently of which tools
/// the agent may execute. The stored body remains the display text.
pub fn present_notification(
    notice: &aj_agent::message::TaskNotification,
) -> std::borrow::Cow<'_, str> {
    match notice.kind {
        aj_agent::message::TaskNotificationKind::Bash => tools::bash::present_notification(notice),
        aj_agent::message::TaskNotificationKind::Agent
        | aj_agent::message::TaskNotificationKind::CodeMode => notice.as_stored(),
    }
}

/// Cross-cutting settings the binary feeds into builtin tool
/// construction.
#[derive(Clone)]
pub struct BuiltinToolOptions {
    /// Forwarded to [`ReadFileTool::with_auto_resize`]. Default
    /// `true`; flip via `image_auto_resize` in `~/.aj/config.toml`.
    pub image_auto_resize: bool,
    /// Forwarded to [`BashTool::new`]. Default `false`; enable
    /// via `bash_rtk` in `~/.aj/config.toml`. Routes eligible bash
    /// commands through `rtk` to compress their output.
    pub bash_rtk: bool,
    /// Where bash writes the spill files carrying a command's full output.
    /// `None` uses the ambient temp directory; set via `spill_dir` in
    /// `~/.aj/config.toml`.
    pub spill_dir: Option<PathBuf>,
    /// Where bash writes the output and exit files of background tasks.
    /// `None` uses the spill directory.
    pub task_dir: Option<PathBuf>,
}

impl Default for BuiltinToolOptions {
    fn default() -> Self {
        Self {
            image_auto_resize: true,
            bash_rtk: false,
            spill_dir: None,
            task_dir: None,
        }
    }
}

/// Build the catalog of every builtin tool, unfiltered.
///
/// Most callers want [`builtin_tools_for_model`], which applies the user's
/// disabled-tools set. This raw catalog is for callers that need the
/// full list regardless of config (e.g. argument-name completion).
pub fn get_builtin_tools(options: &BuiltinToolOptions) -> Vec<ErasedToolDefinition> {
    vec![
        AgentTool::default().into(),
        OracleTool::default().into(),
        ApplyPatchTool.into(),
        BashTool::new(options.bash_rtk, options.spill_dir.clone())
            .with_task_dir(options.task_dir.clone())
            .into(),
        ReadFileTool::with_auto_resize(options.image_auto_resize).into(),
        WriteFileTool.into(),
        EditFileTool.into(),
        TaskStopTool.into(),
        WaitTool.into(),
        CreateGoalTool.into(),
        GetGoalTool.into(),
        UpdateGoalTool.into(),
    ]
}

/// Whether a models.dev family uses the Codex patch editing workflow.
pub fn uses_apply_patch(family: Option<&str>) -> bool {
    family.is_some_and(|family| family == "gpt" || family.starts_with("gpt-"))
}

/// Build the builtin catalog for a model with the user's
/// `disabled_tools` names filtered out, ready for `Agent::with_provider`.
/// Sub-agents inherit the filtered list by cloning, minus the tools that
/// run a child agent (see
/// [`aj_agent::tool::ToolDefinition::runs_child_agent`]).
///
/// The agent tool advertises and executes the model's context default.
/// GPT-family models get the Codex-style patch tool. Other families keep
/// the string-replacement and whole-file editors they are trained to use.
pub fn builtin_tools_for_model(
    options: &BuiltinToolOptions,
    disabled: &[String],
    model: &aj_models::registry::ModelInfo,
) -> Vec<ErasedToolDefinition> {
    let patch_editor = uses_apply_patch(model.family.as_deref())
        && !disabled.iter().any(|name| name == "apply_patch");
    let mut tools = get_builtin_tools(options);
    let agent = tools
        .iter_mut()
        .find(|tool| tool.name == "agent")
        .expect("builtin agent tool");
    *agent = AgentTool::new(model.inherit_parent_context).into();
    tools.retain(|tool| {
        if patch_editor {
            tool.name != "edit_file" && tool.name != "write_file"
        } else {
            tool.name != "apply_patch"
        }
    });
    filter_disabled(tools, disabled)
}

fn filter_disabled(
    mut tools: Vec<ErasedToolDefinition>,
    disabled: &[String],
) -> Vec<ErasedToolDefinition> {
    if !disabled.is_empty() {
        tools.retain(|tool| !disabled.contains(&tool.name));
        tracing::info!(?disabled, "filtered disabled tools");
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(family: Option<&str>) -> aj_models::registry::ModelInfo {
        serde_json::from_value(serde_json::json!({
            "id":"test", "name":"test", "provider":"test", "api":"openai-responses",
            "base_url":"http://localhost", "reasoning":false, "input":["text"],
            "context_window":10000, "max_tokens":1000, "family":family,
        }))
        .unwrap()
    }

    #[test]
    fn call_labels_use_descriptions_tasks_and_owned_fallbacks() {
        let args = serde_json::json!({"description": "Check the build", "command": "cargo test"});
        assert_eq!(
            call_label("bash", &args, Some("background command")),
            "Check the build"
        );
        let args =
            serde_json::json!({"description": " \u{1b}[31m\u{1b}[0m\n", "command": "cargo test"});
        assert_eq!(call_description(&args), None);
        assert_eq!(
            call_label("bash", &args, Some("background command")),
            "background command"
        );
        assert_eq!(call_label("bash", &args, None), "cargo test");
        // A field with the same spelling in an unrelated tool is not a bash command.
        assert_eq!(call_label("other", &args, None), "other");
        assert_eq!(call_label("bash", &serde_json::json!({}), None), "bash");
    }

    #[test]
    fn builtin_tools_drop_disabled_names() {
        let opts = BuiltinToolOptions::default();
        let disabled = vec!["bash".to_string(), "write_file".to_string()];
        let tools = builtin_tools_for_model(&opts, &disabled, &model(None));
        assert!(
            tools.iter().all(|t| !disabled.contains(&t.name)),
            "disabled tools must not appear in the catalog"
        );
        assert_eq!(
            tools.len(),
            builtin_tools_for_model(&opts, &[], &model(None)).len() - disabled.len()
        );
    }

    /// The runner treats a tool that runs a child agent differently (see
    /// [`aj_agent::tool::ToolDefinition::runs_child_agent`]), and it
    /// learns which ones do from the catalog.
    #[test]
    fn the_delegation_tools_say_that_they_run_a_child_agent() {
        let tools = get_builtin_tools(&BuiltinToolOptions::default());
        let delegating: Vec<&str> = tools
            .iter()
            .filter(|tool| tool.runs_child_agent)
            .map(|tool| tool.name.as_str())
            .collect();
        assert_eq!(delegating, ["agent", "oracle"]);
    }

    #[test]
    fn builtin_tools_ignores_unknown_disabled_names() {
        let opts = BuiltinToolOptions::default();
        let disabled = ["no_such_tool".to_string(), "task_output".to_string()];
        let tools = builtin_tools_for_model(&opts, &disabled, &model(None));
        assert_eq!(
            tools.len(),
            builtin_tools_for_model(&opts, &[], &model(None)).len()
        );
    }

    #[test]
    fn model_family_selects_one_editing_workflow() {
        let opts = BuiltinToolOptions::default();
        let gpt = builtin_tools_for_model(&opts, &[], &model(Some("gpt-codex")));
        assert!(gpt.iter().any(|tool| tool.name == "apply_patch"));
        assert!(
            gpt.iter()
                .all(|tool| tool.name != "edit_file" && tool.name != "write_file")
        );
        assert!(uses_apply_patch(Some("gpt-sol")));
        assert!(uses_apply_patch(Some("gpt-mini")));

        let claude = builtin_tools_for_model(&opts, &[], &model(Some("claude-opus")));
        assert!(claude.iter().all(|tool| tool.name != "apply_patch"));
        assert!(claude.iter().any(|tool| tool.name == "edit_file"));
        assert!(claude.iter().any(|tool| tool.name == "write_file"));

        let patch_disabled = builtin_tools_for_model(
            &opts,
            &["apply_patch".to_string()],
            &model(Some("gpt-codex")),
        );
        assert!(patch_disabled.iter().all(|tool| tool.name != "apply_patch"));
        assert!(patch_disabled.iter().any(|tool| tool.name == "edit_file"));
        assert!(patch_disabled.iter().any(|tool| tool.name == "write_file"));
    }
}
