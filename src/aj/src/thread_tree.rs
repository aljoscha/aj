//! A session's user threads in fork order. Browsing is entirely local.
use std::collections::{HashMap, HashSet};

use aj_app::{session_info::ThreadHeading, theme::Theme};
use aj_session::ThreadId;
use aj_wire::{ThreadListing, ThreadPreview, ThreadSummary};
use vaxis::{
    cell::Style,
    key::{Key, Modifiers},
    vxfw::{
        DrawContext, Event, EventContext, MaxSize, RichText, SelectStyles, Size, Surface, TextSpan,
        Widget,
    },
};

use crate::{overlay::select_styles_from_theme, sidebar::ThreadLabels, text::one_line};

/// Visit parents before their descendants. The parent index refers to
/// the traversal, not the creation-ordered directory. Stable sorting keeps
/// creation order for forks at the same point.
pub(crate) fn visit_in_fork_order(
    threads: &[ThreadSummary],
    mut visit: impl FnMut(&ThreadSummary, Option<usize>, bool),
) {
    // The sidebar walks every session, most of which have no forks.
    if let [only] = threads {
        visit(only, None, true);
        return;
    }
    // Directory order is creation order. Parents always precede children.
    // Deleted parents leave additional roots, never synthetic navigation targets.
    let mut seen = HashSet::new();
    let mut children = HashMap::<_, Vec<_>>::new();
    for thread in threads {
        let parent = thread
            .parent
            .map(|(id, _)| id)
            .filter(|id| seen.contains(id));
        if seen.insert(thread.id) {
            children.entry(parent).or_default().push(thread);
        }
    }
    let roots = children.remove(&None).unwrap_or_default();
    let mut stack: Vec<_> = roots
        .into_iter()
        .rev()
        .map(|thread| (thread, None, true))
        .collect();
    let mut emitted = 0;
    while let Some((thread, parent, last)) = stack.pop() {
        if let Some(mut forks) = children.remove(&Some(thread.id)) {
            forks.sort_by_key(|t| t.parent.map(|(_, at)| at));
            let index = emitted;
            stack.extend(
                forks
                    .into_iter()
                    .rev()
                    .enumerate()
                    .map(|(i, fork)| (fork, Some(index), i == 0)),
            );
        }
        visit(thread, parent, last);
        emitted += 1;
    }
}

pub(crate) enum Action {
    Close,
    Open(ThreadId),
    Jump(ThreadId, Option<String>),
    Info(ThreadHeading),
}

struct Row {
    thread: ThreadSummary,
    preview: Option<ThreadPreview>,
    name: String,
    parent: Option<usize>,
    last: bool,
    on_path: bool,
}

type Handler = dyn FnMut(&mut EventContext, Action);

pub(crate) struct ThreadTree {
    session: String,
    current: ThreadId,
    rows: Vec<Row>,
    labels: ThreadLabels,
    selected: usize,
    page: usize,
    styles: SelectStyles,
    action: Box<Handler>,
}

impl ThreadTree {
    pub(crate) fn new(
        session: String,
        current: ThreadId,
        listing: ThreadListing,
        theme: &Theme,
        action: impl FnMut(&mut EventContext, Action) + 'static,
    ) -> Self {
        let mut tree = Self {
            session,
            current,
            rows: Vec::new(),
            labels: ThreadLabels::new(&[]),
            selected: 0,
            page: 1,
            styles: select_styles_from_theme(theme),
            action: Box::new(action),
        };
        tree.refresh(listing);
        tree
    }

    pub(crate) fn refresh(&mut self, listing: ThreadListing) {
        let selected = self.rows.get(self.selected).map(|row| row.thread.id);
        self.labels = ThreadLabels::new(&listing.directory.sessions);
        self.rows.clear();
        self.selected = 0;
        let Some(session) = listing
            .directory
            .sessions
            .into_iter()
            .find(|row| row.id == self.session)
        else {
            return;
        };
        let mut previews: HashMap<_, _> = listing
            .previews
            .into_iter()
            .filter(|p| p.session_id == self.session)
            .map(|mut p| {
                // Don't retain or reflow an arbitrarily large first prompt on each draw.
                if let Some(text) = &mut p.first_prompt {
                    *text = text
                        .chars()
                        .take(1024)
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect();
                }
                (p.thread, p)
            })
            .collect();

        visit_in_fork_order(&session.threads, |thread, parent, last| {
            let preview = previews.remove(&thread.id);
            let name = thread
                .tag
                .as_deref()
                .map(one_line)
                .or_else(|| preview.as_ref()?.first_prompt.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("#{}", self.labels.label(thread.id)));
            self.rows.push(Row {
                thread: thread.clone(),
                preview,
                name,
                parent,
                last,
                on_path: false,
            });
        });
        let current = self
            .rows
            .iter()
            .position(|row| row.thread.id == self.current);
        self.selected = self
            .rows
            .iter()
            .position(|row| Some(row.thread.id) == selected)
            .or(current)
            .unwrap_or(0);
        let mut path = current;
        while let Some(index) = path {
            self.rows[index].on_path = true;
            path = self.rows[index].parent;
        }
    }

    pub(crate) fn heading(&self, id: ThreadId) -> ThreadHeading {
        let thread = self
            .rows
            .iter()
            .find(|row| row.thread.id == id)
            .map(|row| &row.thread);
        ThreadHeading {
            id: Some(id),
            label: format!("#{}", self.labels.label(id)),
            tag: thread.and_then(|t| t.tag.clone()),
            parent: thread
                .and_then(|t| t.parent)
                .map(|(id, _)| format!("#{}", self.labels.label(id))),
            directory: thread
                .and_then(|t| t.working_directory.as_ref())
                .map(|p| p.display().to_string()),
        }
    }

    // Only walk as many ancestors as will fit. Keep the nearest fork visible.
    fn branch(&self, row: &Row, width: u16) -> Vec<TextSpan> {
        let mut parts = Vec::new();
        let mut node = row;
        while let Some(parent) = node.parent {
            if parts.len() >= usize::from(width / 6) {
                if width >= 6 {
                    parts.push(span("… ", self.styles.secondary));
                }
                break;
            }
            let (glyph, style) = if parts.is_empty() {
                let edge = if node.last { "└─ " } else { "├─ " };
                (
                    edge,
                    if node.on_path {
                        self.styles.row_marker
                    } else {
                        self.styles.secondary
                    },
                )
            } else {
                (if node.last { "   " } else { "│  " }, self.styles.secondary)
            };
            parts.push(span(glyph, style));
            node = &self.rows[parent];
        }
        parts.reverse();
        parts
    }
}

fn span(text: impl Into<String>, style: Style) -> TextSpan {
    TextSpan {
        text: text.into(),
        style,
        ..Default::default()
    }
}

impl Widget for ThreadTree {
    fn draw(&mut self, ctx: &DrawContext) -> Surface {
        let Size { width, height } = ctx.max.size();
        let mut surface = Surface::with_size(ctx.max.size());
        if width == 0 || height == 0 {
            return surface;
        }
        let muted = self.styles.secondary;
        let text = self.styles.label;
        let accent = self.styles.row_marker;
        let bold = Style { bold: true, ..text };
        let mut draw = |y: u16, left: Vec<TextSpan>, right: String, selected: bool, lines: u16| {
            let cells = u16::try_from(ctx.string_width(&right)).unwrap_or(0);
            let right_width = if cells > 0 && cells.saturating_add(2) < width / 2 {
                cells + 2
            } else {
                0
            };
            let mut paint = |x: u16, w: u16, parts: Vec<TextSpan>| {
                let size = Size {
                    width: w,
                    height: lines,
                };
                let mut rich = RichText {
                    softwrap: lines > 1,
                    ..RichText::new(parts)
                };
                let block = rich.draw(&ctx.with_constraints(
                    size,
                    MaxSize {
                        width: Some(w),
                        height: Some(lines),
                    },
                ));
                for (i, mut cell) in block.buffer.into_iter().enumerate() {
                    if selected {
                        cell.style.bg = self.styles.selected_bg;
                    }
                    let col = i % usize::from(w);
                    let row = i / usize::from(w);
                    surface.write_cell(
                        x + u16::try_from(col).expect("column fits block"),
                        y + u16::try_from(row).expect("row fits block"),
                        cell,
                    );
                }
            };
            paint(0, width - right_width, left);
            if right_width > 0 {
                paint(
                    width - right_width,
                    right_width,
                    vec![span(format!("  {right}"), muted)],
                );
            }
        };
        let Some(row) = self.rows.get(self.selected) else {
            draw(
                0,
                vec![span("No threads available", muted)],
                String::new(),
                false,
                1,
            );
            return surface;
        };
        let preview = match height {
            0..=5 => 0,
            6..=9 => 3,
            10..=14 => 5,
            _ => 7,
        };
        let hints = u16::from(height > 1);
        self.page = usize::from(height - preview - hints);
        let start = self
            .selected
            .saturating_sub(self.page / 2)
            .min(self.rows.len().saturating_sub(self.page));
        for (i, row) in self.rows.iter().enumerate().skip(start).take(self.page) {
            let mut parts = self.branch(row, width);
            let style = if row.thread.archived {
                muted
            } else if row.on_path {
                Style {
                    bold: row.thread.id == self.current,
                    ..accent
                }
            } else {
                text
            };
            parts.push(span(&row.name, style));
            if row.thread.archived {
                parts.push(span("  archived", muted));
            }
            let count = row
                .preview
                .as_ref()
                .map(|p| {
                    format!(
                        "{} prompt{}",
                        p.prompt_count,
                        if p.prompt_count == 1 { "" } else { "s" }
                    )
                })
                .unwrap_or_default();
            draw(
                u16::try_from(i - start).expect("row fits viewport"),
                parts,
                count,
                i == self.selected,
                1,
            );
        }
        if preview > 0 {
            let y = height - preview - hints;
            let position = format!(" {} / {} ", self.selected + 1, self.rows.len());
            let rule = "─".repeat(usize::from(width).saturating_sub(position.len()));
            draw(
                y,
                vec![span(format!("{rule}{position}"), muted)],
                String::new(),
                false,
                1,
            );
            let label = format!("#{}", self.labels.label(row.thread.id));
            let title = row
                .thread
                .tag
                .as_deref()
                .map(one_line)
                .unwrap_or_else(|| label.clone());
            draw(
                y + 1,
                vec![span(title, bold)],
                if row.thread.tag.is_some() {
                    label
                } else {
                    String::new()
                },
                false,
                1,
            );
            let source = match row.parent {
                Some(index) => format!("Forked from {}", self.rows[index].name),
                None if row.thread.parent.is_some() => "Parent unavailable".into(),
                None => "Original thread".into(),
            };
            let date = row
                .preview
                .as_ref()
                .map(|p| p.created_at.format("%b %e, %H:%M UTC").to_string())
                .unwrap_or_default();
            draw(y + 2, vec![span(source, muted)], date, false, 1);
            if preview >= 5
                && let Some(prompt) = row.preview.as_ref().and_then(|p| p.first_prompt.as_deref())
            {
                draw(
                    y + 3 + u16::from(preview == 7),
                    vec![span(prompt, text)],
                    String::new(),
                    false,
                    2,
                );
            }
        }
        if hints > 0 {
            let mut keys = vec![("Enter", "open")];
            if row.parent.is_some() && row.preview.is_some() {
                keys.push(("f", "fork point"));
            }
            keys.extend([("i", "info"), ("Esc", "close")]);
            if width >= 70 {
                keys.insert(0, ("↑↓", "select"));
                keys.insert(1, ("←→", "branch"));
            }
            let mut parts = Vec::new();
            for (key, desc) in keys {
                parts.push(span(key, self.styles.shortcut));
                let hint = if width >= 45 {
                    format!(" {desc}  ")
                } else {
                    "  ".into()
                };
                parts.push(span(hint, muted));
            }
            draw(height - 1, parts, String::new(), false, 1);
        }
        surface
    }

    fn capture_event(&mut self, ctx: &mut EventContext, event: &Event) {
        let Event::KeyPress(key) = event else {
            return;
        };
        let pressed = |cp| key.matches(cp, Modifiers::empty());
        let ctrl = |ch: char| key.matches(u32::from(ch), Modifiers::CTRL);
        if pressed(Key::ESCAPE) {
            (self.action)(ctx, Action::Close);
        } else if let Some(row) = self.rows.get(self.selected) {
            let end = self.rows.len() - 1;
            if pressed(Key::ENTER) {
                (self.action)(ctx, Action::Open(row.thread.id));
            } else if pressed(u32::from('i')) {
                let heading = self.heading(row.thread.id);
                (self.action)(ctx, Action::Info(heading));
            } else if pressed(u32::from('f')) {
                if let Some((parent, _)) = row.thread.parent
                    && row.parent.is_some()
                    && let Some(preview) = &row.preview
                {
                    (self.action)(ctx, Action::Jump(parent, preview.fork_message.clone()));
                }
            } else if pressed(Key::UP) || ctrl('p') {
                self.selected = self.selected.saturating_sub(1);
            } else if pressed(Key::DOWN) || ctrl('n') {
                self.selected = (self.selected + 1).min(end);
            } else if pressed(Key::LEFT) || ctrl('b') {
                self.selected = row.parent.unwrap_or(self.selected);
            } else if (pressed(Key::RIGHT) || ctrl('f'))
                && self
                    .rows
                    .get(self.selected + 1)
                    .is_some_and(|next| next.parent == Some(self.selected))
            {
                self.selected += 1;
            } else if pressed(Key::PAGE_UP) {
                self.selected = self.selected.saturating_sub(self.page);
            } else if pressed(Key::PAGE_DOWN) {
                self.selected = (self.selected + self.page).min(end);
            } else if pressed(Key::HOME) {
                self.selected = 0;
            } else if pressed(Key::END) {
                self.selected = end;
            }
        }
        ctx.consume_and_redraw();
    }

    fn wants_events(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{draw_ctx, rows};
    use aj_app::theme::ColorMode;
    use chrono::Utc;
    use std::{cell::RefCell, rc::Rc};

    fn id(n: u128) -> ThreadId {
        ThreadId::from_u128(n)
    }
    fn thread(n: u128, parent: Option<(u128, u64)>, tag: &str) -> ThreadSummary {
        ThreadSummary {
            id: id(n),
            parent: parent.map(|(p, s)| (id(p), s)),
            tag: (!tag.is_empty()).then(|| tag.into()),
            archived: false,
            live: false,
            working_directory: None,
            working: false,
            last_turn: None,
            interrupted: false,
            last_seq: None,
            last_activity: Utc::now(),
        }
    }

    fn listing(threads: Vec<ThreadSummary>) -> ThreadListing {
        let mut listing = ThreadListing::default();
        listing.directory.sessions.push(aj_wire::SessionSummary {
            id: "here".into(),
            threads,
            live: false,
            working: false,
            last_seq: None,
            last_activity: Utc::now(),
            tag: None,
            host: None,
            unreachable: false,
            archived: false,
            other_project: false,
        });
        listing
    }

    fn press(tree: &mut ThreadTree, codepoint: u32) {
        tree.capture_event(
            &mut EventContext::new(),
            &Event::KeyPress(Key {
                codepoint,
                ..Default::default()
            }),
        );
    }

    #[test]
    fn branches_follow_fork_positions_then_creation_and_navigation_survives_refresh() {
        let mut data = listing(vec![
            thread(1, None, "design"),
            thread(4, Some((1, 90)), "later fork point"),
            thread(3, Some((1, 20)), "experiment"),
            thread(2, Some((1, 20)), ""),
            thread(5, Some((3, 45)), "chosen"),
        ]);
        let events = Rc::new(RefCell::new(Vec::new()));
        let sent = Rc::clone(&events);
        let theme = Theme::bundled_dark_with_mode(ColorMode::Truecolor);
        let mut tree = ThreadTree::new(
            "here".into(),
            id(5),
            data.clone(),
            &theme,
            move |_, action| sent.borrow_mut().push(action),
        );
        press(&mut tree, Key::LEFT);
        press(&mut tree, Key::RIGHT);
        press(&mut tree, Key::DOWN);
        data.directory.sessions[0]
            .threads
            .push(thread(6, Some((1, 10)), "early"));
        data.previews.push(ThreadPreview {
            session_id: "here".into(),
            thread: id(2),
            created_at: Utc::now(),
            prompt_count: 5,
            fork_message: Some("anchor".into()),
            first_prompt: Some("Explore\r\nthis approach.".into()),
        });
        tree.refresh(data);
        let surface = tree.draw(&draw_ctx(80, Some(18)));
        let lines = rows(&surface);
        assert_eq!(
            &lines[..4],
            ["design", "├─ early", "├─ experiment", "│  └─ chosen"]
        );
        assert!(lines[4].starts_with("├─ Explore") && lines[4].ends_with("5 prompts"));
        assert_eq!(lines[5], "└─ later fork point");
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("Forked from design"))
        );
        assert_eq!(surface.read_cell(6, 3).style.fg, tree.styles.row_marker.fg);
        assert!(surface.read_cell(6, 3).style.bold);
        assert_eq!(surface.read_cell(79, 4).style.bg, tree.styles.selected_bg);
        press(&mut tree, u32::from('f'));
        press(&mut tree, u32::from('i'));
        press(&mut tree, Key::ENTER);
        press(&mut tree, Key::ESCAPE);
        assert!(matches!(events.borrow().as_slice(),
              [Action::Jump(parent,Some(anchor)),Action::Info(info),Action::Open(thread),Action::Close] if *parent==id(1) && anchor=="anchor" && info.id==Some(id(2)) && *thread==id(2)));
    }

    #[test]
    fn control_keys_navigate_rows_and_branches_without_opening_them() {
        let data = listing(vec![
            thread(1, None, "root"),
            thread(2, Some((1, 10)), "first"),
            thread(3, Some((1, 20)), "second"),
        ]);
        let theme = Theme::bundled_dark_with_mode(ColorMode::Truecolor);
        let mut tree = ThreadTree::new("here".into(), id(2), data, &theme, |_, _| {
            panic!("navigation must not open a thread")
        });
        for (ch, target) in [('n', 3), ('b', 1), ('f', 2), ('p', 1)] {
            tree.capture_event(
                &mut EventContext::new(),
                &Event::KeyPress(Key {
                    codepoint: u32::from(ch),
                    mods: Modifiers::CTRL,
                    ..Default::default()
                }),
            );
            assert_eq!(tree.rows[tree.selected].thread.id, id(target), "Ctrl+{ch}");
        }
    }

    #[test]
    fn deep_tree_keeps_leaf_visible_and_missing_parent_is_not_a_target() {
        let mut data = vec![thread(2, Some((1, 10)), "survivor")];
        data.extend((3..=1024).map(|i| thread(i, Some((i - 1, 10)), "leaf")));
        let mut tree = ThreadTree::new(
            "here".into(),
            id(1024),
            listing(data),
            &Theme::bundled_light_with_mode(ColorMode::Truecolor),
            |_, _| panic!("missing parent must not emit a jump"),
        );
        let lines = rows(&tree.draw(&draw_ctx(24, Some(6))));
        assert!(lines[1].contains("leaf"));
        assert_eq!(lines[5], "Enter  i  Esc");
        press(&mut tree, Key::HOME);
        press(&mut tree, u32::from('f'));
        let lines = rows(&tree.draw(&draw_ctx(24, Some(6))));
        assert!(lines[0].starts_with("survivor"));
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("Parent unavailable"))
        );
    }
}
