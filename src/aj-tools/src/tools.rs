//! Built-in tools for AJ.

pub mod agent;
pub mod apply_patch;
pub mod bash;
pub mod edit_file;
pub mod goal;
pub mod oracle;
pub mod read_file;
pub mod task;
pub mod wait;
pub mod write_file;

/// Report a file error to the model and UI, retaining the supplied path
/// as the collapsed summary even when the path itself is invalid.
fn file_error(path: &str, error: String) -> aj_agent::tool::ToolOutcome {
    aj_agent::tool::ToolOutcome {
        structured_content: None,
        content: vec![aj_models::types::UserContent::text(error.clone())],
        details: aj_agent::tool::ToolDetails::Text {
            summary: std::path::Path::new(path).display().to_string(),
            body: error,
        },
        is_error: true,
    }
}
