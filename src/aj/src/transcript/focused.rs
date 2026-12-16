//! A presentation-only projection. Original entry indices stay intact so
//! selection, message navigation and thread anchors keep their identities.
//! Hidden activity has zero height. Assistant blocks are projected separately
//! because one message can contain both thinking and user-facing prose.

use std::collections::HashSet;
use std::ops::Range;

use super::*;
use aj_app::chat::RunningActivity;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct GroupId(EntryId, usize);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Part {
    Header {
        id: GroupId,
        label: String,
        running: Vec<RunningLabel>,
        failed: bool,
        selected: bool,
    },
    Body,
    Assistant(Range<usize>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RunningLabel {
    name: String,
    description: Option<String>,
}

impl RunningLabel {
    fn new(name: &str, label: &str) -> Self {
        let name = short(name);
        let description = short(label);
        Self {
            description: (!description.is_empty() && description != name).then_some(description),
            name,
        }
    }
}

#[derive(Default)]
pub(super) struct FocusedTranscript {
    parts: HashMap<EntryId, Vec<Part>>,
    overrides: HashMap<(AgentId, GroupId), bool>,
    groups: Vec<(GroupId, usize, bool)>,
    headers: HashMap<EntryId, Vec<(Range<usize>, GroupId)>>,
    pub selected: Option<GroupId>,
    expand_all: bool,
}

struct Group {
    id: GroupId,
    index: usize,
    open: bool,
    counts: Vec<(String, usize)>,
    running: Vec<RunningLabel>,
    scripts: HashSet<RunningActivity>,
    failures: usize,
    task_failures: usize,
    stopped_tasks: usize,
}

impl Group {
    fn activity(&mut self, activity: RunningActivity) {
        match activity {
            RunningActivity::Operation { name, label } => {
                self.running.push(RunningLabel::new(&name, &label));
            }
            script @ RunningActivity::Script(_) => {
                self.scripts.insert(script);
            }
        }
    }

    fn count(&mut self, name: &str) {
        if let Some((_, count)) = self.counts.iter_mut().find(|(n, _)| n == name) {
            *count += 1;
        } else {
            self.counts.push((name.to_owned(), 1));
        }
    }

    fn label(&self) -> String {
        let mut fields = self
            .counts
            .iter()
            .map(|(name, count)| format!("{name} ×{count}"))
            .collect::<Vec<_>>();
        if fields.is_empty() {
            fields.push("Activity".into());
        }
        // Outcomes are counts only. Their details are one expand away, and
        // the header's error style already draws the eye to them.
        if self.failures > 0 {
            fields.push(format!("{} failed", self.failures));
        }
        for (outcome, tasks) in [
            ("failed", self.task_failures),
            ("stopped", self.stopped_tasks),
        ] {
            if tasks > 0 {
                let plural = if tasks == 1 { "" } else { "s" };
                fields.push(format!("{tasks} task{plural} {outcome}"));
            }
        }
        format!(
            "{} {}",
            if self.open { "▾" } else { "▸" },
            fields.join(" · ")
        )
    }
}

/// A label never introduces terminal controls or extra lines into the header.
fn short(text: &str) -> String {
    sanitize_terminal_output(text)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .replace('\t', " ")
}

fn clipped(text: &str, width: usize, ctx: &DrawContext) -> String {
    let mut used = 0;
    let mut end = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        used += ctx.string_width(grapheme);
        if used > width {
            let mut prefix = String::new();
            let mut remaining = width.saturating_sub(ctx.string_width("…"));
            for grapheme in text[..end].graphemes(true) {
                let cells = ctx.string_width(grapheme);
                if cells > remaining {
                    break;
                }
                prefix.push_str(grapheme);
                remaining -= cells;
            }
            if width > 0 {
                prefix.push('…');
            }
            return prefix;
        }
        end = index + grapheme.len();
    }
    text.to_owned()
}

/// Reserve the count and navigation hint before shortening the running label.
/// Width is measured at draw time so resizing cannot make a header wrap.
fn header(label: &str, running: &[RunningLabel], selected: bool, ctx: &DrawContext) -> String {
    let width = ctx
        .max
        .width
        .map_or(usize::MAX, |w| usize::from(w.saturating_sub(PADDING_X)));
    let hint = if selected { " · Enter to toggle" } else { "" };
    let Some(first) = running.first() else {
        return clipped(&format!("{label}{hint}"), width, ctx);
    };
    let more = if running.len() > 1 {
        format!(" +{} more", running.len() - 1)
    } else {
        String::new()
    };
    let prefix = format!("{label} · running: {}", first.name);
    let mut body = prefix.clone();
    let mut suffix = format!("{more}{hint}");
    if let Some(description) = &first.description
        // Omit detail when there is no room for even a balanced `(…)`.
        && ctx.string_width(&prefix) + ctx.string_width(&suffix) + 4 <= width
    {
        body = format!("{prefix} ({description}");
        suffix.insert(0, ')');
    }
    let remaining = width.saturating_sub(ctx.string_width(&suffix));
    clipped(
        &format!("{}{suffix}", clipped(&body, remaining, ctx)),
        width,
        ctx,
    )
}

impl FocusedTranscript {
    pub fn rebuild(&mut self, chat: &ChatState, display: TranscriptDisplay) {
        self.parts.clear();
        self.groups.clear();
        if self.expand_all != display.tools_expanded {
            self.overrides.clear();
            self.expand_all = display.tools_expanded;
        }
        if display.transcript_mode != aj_conf::TranscriptMode::Focused {
            self.headers.clear();
            return;
        }
        let Some(transcript) = chat.transcript(chat.active_view()) else {
            return;
        };
        let mut group = None;
        for (index, entry) in transcript.entries().iter().enumerate() {
            self.parts.insert(entry.id, Vec::new());
            match &entry.kind {
                EntryKind::Assistant(a) => {
                    for (block, content) in a.message.content.iter().enumerate() {
                        match content {
                            AssistantContent::Thinking(_) => {
                                let g = self.activity(&mut group, chat, entry.id, index, block);
                                g.count("thinking");
                                if !a.finalized && block + 1 == a.message.content.len() {
                                    g.running.push(RunningLabel::new("thinking", ""));
                                }
                                if g.open {
                                    self.push(entry.id, Part::Assistant(block..block + 1));
                                }
                            }
                            AssistantContent::Text(t) if !t.text.is_empty() => {
                                self.finish(&mut group);
                                self.push(entry.id, Part::Assistant(block..block + 1));
                            }
                            _ => {}
                        }
                    }
                }
                EntryKind::Tool(tool) => {
                    let g = self.activity(&mut group, chat, entry.id, index, 0);
                    g.count(&tool.tool);
                    if let Some(activity) = tool.running_activity(chat.tasks()) {
                        g.activity(activity);
                    }
                    let untracked = std::collections::BTreeMap::new();
                    let tasks = if tool.launched_task(chat.tasks()).is_some() {
                        chat.tasks()
                    } else {
                        &untracked
                    };
                    if crate::tool_cell::derive_status(tool, tasks)
                        == crate::tool_cell::VisualStatus::Failed
                    {
                        g.failures += 1;
                    }
                    if g.open {
                        self.push(entry.id, Part::Body);
                    }
                }
                EntryKind::SubAgent(sub) => {
                    let g = self.activity(&mut group, chat, entry.id, index, 0);
                    // Delegation calls are represented by boxes instead of
                    // tool entries in the transcript model.
                    g.count(if sub.tool_name.is_empty() {
                        "agent"
                    } else {
                        &sub.tool_name
                    });
                    if let Some(activity) = sub.running_activity() {
                        g.activity(activity);
                    } else if matches!(
                        sub.status,
                        SubAgentStatus::Failed | SubAgentStatus::Truncated
                    ) {
                        g.failures += 1;
                    }
                    if g.open {
                        self.push(entry.id, Part::Body);
                    }
                }
                EntryKind::TaskNotification(notification) => {
                    let g = self.activity(&mut group, chat, entry.id, index, 0);
                    // A completion is a result, not another invocation of the
                    // launching tool. Keep its outcome distinct from tool failures.
                    g.count("task results");
                    // A non-zero exit code is the command's answer, not a
                    // broken task (see `tool_cell::VisualStatus::Exited`).
                    match notification.outcome {
                        TaskOutcome::Succeeded | TaskOutcome::Failed { code: Some(_) } => {}
                        TaskOutcome::Failed { code: None } => g.task_failures += 1,
                        TaskOutcome::Killed => g.stopped_tasks += 1,
                    }
                    if g.open {
                        self.push(entry.id, Part::Body);
                    }
                }
                EntryKind::RoundUsage(_) if group.is_some() => {
                    if group.as_ref().is_some_and(|g| g.open) {
                        self.push(entry.id, Part::Body);
                    }
                }
                _ => {
                    self.finish(&mut group);
                    self.push(entry.id, Part::Body);
                }
            }
        }
        self.finish(&mut group);
    }

    fn push(&mut self, id: EntryId, part: Part) {
        self.parts.entry(id).or_default().push(part);
    }

    fn activity<'a>(
        &mut self,
        group: &'a mut Option<Group>,
        chat: &ChatState,
        entry: EntryId,
        index: usize,
        block: usize,
    ) -> &'a mut Group {
        group.get_or_insert_with(|| {
            let id = GroupId(entry, block);
            let open = self
                .overrides
                .get(&(chat.active_view(), id))
                .copied()
                .unwrap_or(self.expand_all);
            self.push(
                entry,
                Part::Header {
                    id,
                    label: String::new(),
                    running: Vec::new(),
                    failed: false,
                    selected: false,
                },
            );
            Group {
                id,
                index,
                open,
                counts: Vec::new(),
                running: Vec::new(),
                scripts: HashSet::new(),
                failures: 0,
                task_failures: 0,
                stopped_tasks: 0,
            }
        })
    }

    fn finish(&mut self, group: &mut Option<Group>) {
        let Some(mut g) = group.take() else { return };
        // Nested calls explain the work. The evaluator is only useful as a
        // fallback when a script is running without visible child activity.
        if g.running.is_empty() {
            g.running
                .resize(g.scripts.len(), RunningLabel::new("script", ""));
        }
        let label = g.label();
        if let Some(parts) = self.parts.get_mut(&g.id.0) {
            for part in parts {
                if let Part::Header {
                    id,
                    label: text,
                    running,
                    failed,
                    selected,
                } = part
                    && *id == g.id
                {
                    *text = label;
                    *running = g.running;
                    *failed = g.failures + g.task_failures + g.stopped_tasks > 0;
                    *selected = self.selected == Some(g.id);
                    break;
                }
            }
        }
        self.groups.push((g.id, g.index, g.open));
    }

    pub fn toggle(&mut self, agent: AgentId, id: GroupId) {
        if let Some((_, _, open)) = self.groups.iter().find(|(key, _, _)| *key == id) {
            self.overrides.insert((agent, id), !open);
        }
    }

    pub fn navigate(&mut self, cursor: usize, forward: bool) -> Option<(usize, EntryId)> {
        let current = self
            .selected
            .and_then(|id| self.groups.iter().position(|(key, _, _)| *key == id));
        let next = if let Some(current) = current {
            if forward {
                current.checked_add(1)
            } else {
                current.checked_sub(1)
            }
        } else if forward {
            self.groups
                .iter()
                .position(|(_, index, _)| *index >= cursor)
        } else {
            self.groups
                .iter()
                .rposition(|(_, index, _)| *index <= cursor)
        }?;
        let (id, index, _) = *self.groups.get(next)?;
        self.selected = Some(id);
        Some((index, id.0))
    }

    pub fn selected_line(&self) -> Option<usize> {
        let selected = self.selected?;
        self.headers
            .get(&selected.0)?
            .iter()
            .find(|(_, id)| *id == selected)
            .map(|(range, _)| range.start)
    }

    pub fn hash(&self, entry: EntryId, hasher: &mut DefaultHasher) {
        self.parts.get(&entry).hash(hasher);
    }

    pub fn shows_body(&self, entry: EntryId) -> bool {
        self.parts
            .get(&entry)
            .is_none_or(|parts| parts.contains(&Part::Body))
    }

    pub fn header_at(&self, entry: EntryId, line: usize) -> Option<GroupId> {
        self.headers
            .get(&entry)?
            .iter()
            .find(|(range, _)| range.contains(&line))
            .map(|(_, id)| *id)
    }

    pub fn body_at(&self, entry: EntryId, line: usize) -> bool {
        self.shows_body(entry)
            && self
                .headers
                .get(&entry)
                .and_then(|headers| headers.last())
                .is_none_or(|(range, _)| line > range.end)
    }

    pub fn draw(
        &mut self,
        entry: &Entry,
        chat: &ChatState,
        display: TranscriptDisplay,
        styles: &TranscriptStyles,
        focus: Option<&[TextSpan]>,
        image: ImageRender,
        ctx: &DrawContext,
    ) -> Surface {
        let Some(parts) = self.parts.get(&entry.id) else {
            return build_entry_widget(entry, chat, display, styles, focus, image)
                .into_indented_boxed()
                .draw(ctx);
        };
        let mut result = Surface::empty();
        let mut headers = Vec::new();
        for part in parts {
            let mut widget: Box<dyn Widget> = match part {
                Part::Header {
                    label,
                    running,
                    failed,
                    selected,
                    ..
                } => {
                    let style = if *selected {
                        styles.accent
                    } else if *failed {
                        styles.error
                    } else {
                        styles.dim
                    };
                    let text = format!("{}\n\n", header(label, running, *selected, ctx));
                    Box::new(indent_entry(RichText::new(vec![TextSpan {
                        text,
                        style,
                        ..TextSpan::default()
                    }])))
                }
                Part::Body => build_entry_widget(entry, chat, display, styles, focus, image)
                    .into_indented_boxed(),
                Part::Assistant(range) => {
                    let EntryKind::Assistant(a) = &entry.kind else {
                        continue;
                    };
                    Box::new(indent_entry(build_assistant_blocks(
                        &a.message.content[range.clone()],
                        display.show_thinking_block,
                        display.syntax_highlight,
                        styles,
                    )))
                }
            };
            let surface = widget.draw(ctx);
            let start = result.size.height;
            result.size.width = result.size.width.max(surface.size.width);
            result.size.height = start.saturating_add(surface.size.height);
            if let Part::Header { id, .. } = part {
                headers.push((
                    usize::from(start)..usize::from(result.size.height.saturating_sub(1)),
                    *id,
                ));
            }
            result.children.push(SubSurface {
                origin: RelativePoint {
                    row: i32::from(start),
                    col: 0,
                },
                surface,
                z_index: 0,
            });
        }
        self.headers.insert(entry.id, headers);
        result
    }
}
