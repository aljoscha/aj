//! Finds the tool calls and turns an interrupted session left open.
//!
//! This module identifies unanswered calls and unfinished turns from stored
//! context. The application owns recovery writes. Calls abandoned by a
//! provider error or summarized away by compaction need no result.

use std::collections::HashSet;

use aj_models::types::{AssistantContent, Message, StopReason};

use crate::log::{LogEntryKind, LogSnapshot, ThreadHistory};

/// The tool calls in the branch's model context that have no
/// result, as `(id, tool name)` in call order.
///
/// Calls in errored or aborted assistant responses are abandoned provider
/// output, not interrupted executions. They are excluded along with those
/// responses by model-context construction and need no result. Neither
/// does a call the last compaction summarized away: it is not in the
/// model's context, and a result would have nothing to answer there.
pub fn unanswered_tool_calls(branch: &ThreadHistory) -> Vec<(String, String)> {
    let mut used: Vec<(String, String)> = Vec::new();
    let mut resolved: HashSet<String> = HashSet::new();
    for entry in branch.context_entries() {
        let msg = match &entry.entry {
            LogEntryKind::Message { message } => message,
            _ => continue,
        };
        match msg.as_stored_wire() {
            Some(Message::Assistant(a))
                if matches!(a.stop_reason, StopReason::Error | StopReason::Aborted) => {}
            Some(Message::Assistant(a)) => {
                for c in &a.content {
                    if let AssistantContent::ToolCall(tc) = c
                        && !used.iter().any(|(id, _)| *id == tc.id)
                    {
                        used.push((tc.id.clone(), tc.name.clone()));
                    }
                }
            }
            Some(Message::ToolResult(tr)) => {
                resolved.insert(tr.tool_call_id.clone());
            }
            _ => {}
        }
    }
    used.retain(|(id, _)| !resolved.contains(id));
    used
}

/// The unanswered tool calls of `branch` that spawned a sub-agent,
/// as `(call id, tool name, sub-agent)` in call order. The parent's call
/// waited for that sub-agent's report and did not get it.
///
/// A spawn record names the call that spawned its sub-agent, which is the
/// only tie between the two. An entry from before it did names none, and
/// its call is not found here. `log` holds the spawn records, as the
/// snapshot `branch` was taken from does (see
/// [`crate::SessionLog::branch_read`]).
pub fn unanswered_spawns(
    log: &LogSnapshot,
    branch: &ThreadHistory,
) -> Vec<(String, String, usize)> {
    let entries = log.entries_in_order();
    let spawned = |call: &str| {
        entries
            .iter()
            .find_map(|entry| match (&entry.entry, entry.agent_id) {
                (LogEntryKind::SubAgentSpawn { call_id, .. }, agent)
                    if call_id.as_deref() == Some(call) =>
                {
                    agent
                }
                _ => None,
            })
    };
    let open = unanswered_tool_calls(branch).into_iter();
    open.filter_map(|(call, tool)| {
        let agent = spawned(&call)?;
        Some((call, tool, agent))
    })
    .collect()
}

/// Whether the branch ends on input the model never answered: its last
/// message is not a completed assistant message. That is what a turn cut
/// short by a crash, a restart, a cancellation or a provider error leaves
/// behind, including synthesized interruption results. The transcript does
/// not distinguish these cases. The stored [`crate::TurnState`] identifies
/// abandoned turns. An errored or aborted assistant message does not count
/// as an answer, because model-context construction drops it.
pub fn turn_unanswered(branch: &ThreadHistory) -> bool {
    let answered = branch.entries().iter().rev().find_map(|entry| {
        let LogEntryKind::Message { message } = &entry.entry else {
            return None;
        };
        Some(matches!(
            message.as_stored_wire(),
            Some(Message::Assistant(a))
                if !matches!(a.stop_reason, StopReason::Error | StopReason::Aborted)
        ))
    });
    answered == Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::SessionLog;
    use crate::log::test_support::message_entry;
    use crate::persistence::ProjectSessions;
    use aj_agent::{events::AgentId, message::AgentMessage};
    use aj_models::types::{
        AssistantContent, AssistantMessage, TextContent, ToolCall, ToolResultMessage, UserMessage,
    };
    use serde_json::json;
    use tempfile::TempDir;

    fn fresh_log() -> (TempDir, SessionLog) {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".to_string()).expect("sp");
        (dir, log)
    }

    fn user(text: &str) -> AgentMessage {
        AgentMessage::wire(Message::User(UserMessage::text(text)))
    }

    fn assistant_tool_call(id: &str, name: &str) -> AgentMessage {
        AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::ToolCall(ToolCall {
                is_raw: false,
                id: id.to_string(),
                name: name.to_string(),
                arguments: json!({}),
            })],
            ..AssistantMessage::empty()
        }))
    }

    fn assistant_text(text: &str) -> AgentMessage {
        AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
            })],
            ..AssistantMessage::empty()
        }))
    }

    fn tool_result_msg(id: &str, name: &str, body: &str, is_error: bool) -> AgentMessage {
        AgentMessage::wire(Message::ToolResult(ToolResultMessage::text(
            id, name, body, is_error,
        )))
    }

    #[test]
    fn a_turn_is_unanswered_until_a_completed_assistant_message_ends_it() {
        let (_dir, mut log) = fresh_log();
        let mut ended = |message: AgentMessage| {
            log.append(AgentId::Main, message_entry(message))
                .expect("append");
            let head = log.latest_leaf(AgentId::Main).expect("head");
            let branch = log.all().linearize(&head, AgentId::Main);
            turn_unanswered(&branch)
        };
        assert!(ended(user("hi")));
        assert!(!ended(assistant_tool_call("tu-1", "ping")));
        assert!(ended(tool_result_msg("tu-1", "ping", "interrupted", true)));
        let mut aborted = AssistantMessage::empty();
        aborted.stop_reason = StopReason::Aborted;
        assert!(ended(AgentMessage::wire(Message::Assistant(aborted))));
        assert!(!ended(assistant_text("done")));
    }
}
