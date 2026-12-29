//! Meaning of running activity, independent of transcript layout.

use std::collections::BTreeMap;

use aj_agent::code_mode;
use aj_agent::tool::{TaskId, TaskStatus, ToolDetails};

use super::{SubAgentEntry, SubAgentStatus, TaskInfo, ToolEntry, ToolStatus};

/// A running operation, or the evaluator whose child operations explain its
/// work. Views may omit script wrappers while showing those operations.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RunningActivity {
    Operation { name: String, label: String },
    Script(code_mode::ActivityId),
}

impl ToolEntry {
    /// The task associated with this cell. A stored bash result supplies its
    /// id after replay, when the live task-start announcement was not seen.
    pub fn task_id(&self) -> Option<TaskId> {
        match &self.details {
            Some(ToolDetails::Bash {
                task_id: Some(id), ..
            }) => Some(*id),
            _ => self.task,
        }
    }

    /// A fork can reuse a task number shown in inherited history. A stored
    /// number alone is a badge, not a link to the current thread's work.
    pub fn launched_task<'a>(&self, tasks: &'a BTreeMap<TaskId, TaskInfo>) -> Option<&'a TaskInfo> {
        // Only a badge resolved by owner and call can link a task. Separate
        // agents may also reuse the same provider call id.
        let id = self.task?;
        tasks
            .get(&id)
            .filter(|_| self.task_id() == Some(id))
            .filter(|task| !self.call_id.is_empty() && task.call_id == self.call_id)
    }

    /// Current activity, including a task that outlives its launching call.
    /// A known task's status takes precedence over the call's status.
    pub fn running_activity(&self, tasks: &BTreeMap<TaskId, TaskInfo>) -> Option<RunningActivity> {
        // The fork point may fall between an inherited call and its result.
        if self.inherited_from.is_some() {
            return None;
        }
        let task = self.launched_task(tasks);
        let running = task.map_or(self.status == ToolStatus::Running, |t| {
            t.status == TaskStatus::Running
        });
        if !running {
            return None;
        }
        if let Some(id) =
            code_mode::activity_id(&self.tool, &self.call_id, &self.args, task.map(|t| &t.kind))
        {
            return Some(RunningActivity::Script(id));
        }
        Some(RunningActivity::Operation {
            name: self.tool.clone(),
            label: aj_tools::call_label(&self.tool, &self.args, task.map(|t| t.label.as_str()))
                .to_owned(),
        })
    }
}

impl SubAgentEntry {
    /// The short assignment description, falling back to the full task.
    pub fn running_activity(&self) -> Option<RunningActivity> {
        (self.status == SubAgentStatus::Running).then(|| RunningActivity::Operation {
            name: if self.tool_name.is_empty() {
                "agent".into()
            } else {
                self.tool_name.clone()
            },
            label: self
                .description
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .unwrap_or(&self.task)
                .to_owned(),
        })
    }
}
