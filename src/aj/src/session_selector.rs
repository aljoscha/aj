//! Thread switching over a session directory snapshot, enriched with session previews.
//! The first thread retains session context. Additional threads use their stored
//! IDs and tags, and every stored row routes to its exact thread address.
//! Archive reveal is local to this overlay and never starts another preview read.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use aj_app::keybindings::{
    ACTION_SESSION_DELETE, ACTION_THREAD_DELETE, ACTION_THREAD_TOGGLE_ARCHIVED, action_shortcut,
};
use aj_app::session::SessionRequest;
use aj_session::ThreadId;
use aj_wire::{DirectoryHost, SessionSummary};
use aj_wire::{SessionPreview, ThreadAddress};
use chrono::{DateTime, Datelike, Utc};
use vaxis::vxfw::{
    DrawContext, Event, EventContext, FilterableSelect, OverlayWindow, RelativePoint, SelectColumn,
    SelectItem, SubSurface, Surface, TextAlign, Widget, draw_widget, to_widget_ref,
};

use crate::interactive::OverlayHandles;
use crate::keymap::action_matches;
use crate::overlay::{
    OverlayPlacement, OverlayStack, close_all, close_key_label, close_top, confirm_key_label,
};
use crate::settings_ui::push_window;
use crate::sidebar::{FOCUS_MARKER, host_label, session_label, session_label_source};
use crate::text::one_line;

/// Maximum length of an id-derived fallback label.
const FALLBACK_LABEL_MAX_CHARS: usize = 60;

/// How wide the tag column may get before truncating with an ellipsis. A tag
/// can be 80 bytes, and the column is sized to the widest one on show, so
/// without a cap a single long label would push the preview off the overlay.
const TAG_COLUMN_MAX_CHARS: usize = 16;

/// Typed as the query's first character, this narrows the filter to tags
/// (see [`FilterableSelect::set_scope_sigil`]). Anywhere else it is ordinary
/// text.
const TAG_SCOPE_SIGIL: char = '#';

/// Routing identity is independent of labels and the changing preview search corpus.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectorTarget {
    session: String,
    thread: Option<ThreadId>,
}

impl SelectorTarget {
    fn request(self) -> SessionRequest {
        match self.thread {
            Some(thread) => SessionRequest::ResumeThread(ThreadAddress {
                session: self.session,
                thread,
            }),
            None => SessionRequest::Resume(self.session),
        }
    }
}

/// A parked request for the host to scan session previews and fill the
/// selector's list. The select handle is `!Send`, so it stays on the UI
/// thread. The spawned scan produces only the (Send) previews.
pub(crate) struct SessionScan {
    pub(crate) select: Rc<RefCell<FilterableSelect>>,
    /// The active session id, for its leading marker and pre-selection.
    current: String,
    current_thread: Option<ThreadId>,
    /// filter_key -> target, indexed on open and preview updates, and read
    /// by the confirm callback (which sees only the row's filter key).
    ids: Rc<RefCell<HashMap<String, SelectorTarget>>>,
    /// Every preview delivered so far, archived ones included, shared with
    /// the widget so its toggle can rebuild the rows without rescanning.
    rows: SelectorRows,
    /// Whether archived sessions are being shown, flipped by the widget's
    /// toggle and read here so a batch arriving after it lands filters the
    /// same way.
    reveal: Rc<Cell<bool>>,
    window: Option<Rc<RefCell<OverlayWindow>>>,
}

impl SessionScan {
    pub(crate) fn is_open(&self, stack: &OverlayStack) -> bool {
        stack
            .top()
            .is_some_and(|overlay| Rc::ptr_eq(&overlay.focus, &self.select.borrow().focus_target()))
    }

    /// The sessions this selector opened with, in directory order, archived
    /// ones included: the ids its preview read asks for.
    pub(crate) fn session_ids(&self) -> Vec<String> {
        self.rows.rows.iter().map(|row| row.id.clone()).collect()
    }

    pub(crate) fn finish(&self, failed: bool) {
        if let Some(window) = &self.window {
            window.borrow_mut().title = if failed {
                "Switch thread · preview search incomplete"
            } else {
                "Switch thread"
            }
            .to_string();
        }
    }
}

/// Rows the shared selector widget can rebuild when its archived toggle
/// changes. The directory owns membership, order, tags, and archive state.
#[derive(Clone)]
struct SelectorRows {
    labels: crate::sidebar::ThreadLabels,
    rows: Vec<SessionSummary>,
    hosts: Vec<DirectoryHost>,
    previews: Rc<RefCell<Vec<SessionPreview>>>,
}

impl SelectorRows {
    fn items(
        &self,
        ids: &Rc<RefCell<HashMap<String, SelectorTarget>>>,
        current: &str,
        current_thread: Option<ThreadId>,
        reveal: bool,
        now: DateTime<Utc>,
    ) -> Vec<SelectItem> {
        build_items(ids, self, (current, current_thread), reveal, now)
    }
}

/// Open over a directory snapshot and park a preview scan in
/// `handles.session_scan`. Basic rows remain selectable while previews load
/// or when a host cannot supply them. Reopening refreshes both the directory
/// snapshot and previews. A stored thread parks [`SessionRequest::ResumeThread`],
/// with [`SessionRequest::Resume`] reserved for legacy session rows, and closes
/// the overlay. Esc closes without a request. Does not move focus: the caller
/// posts the refocus event.
///
/// A switch is never refused for being busy. The session left behind stays
/// attached and keeps folding, so its turn finishes unwatched.
pub(crate) fn open_session_selector(
    handles: &OverlayHandles,
    directory: &aj_app::directory::SessionDirectory,
) {
    // Preserve store-wide label lengths while requesting previews only
    // for sessions this client can select in the current project view.
    let rows = SelectorRows {
        labels: crate::sidebar::ThreadLabels::new(directory.rows()),
        rows: directory.project_rows().cloned().collect(),
        hosts: directory.hosts().to_vec(),
        previews: Rc::new(RefCell::new(Vec::new())),
    };
    open_selector(
        handles,
        directory.focused().to_owned(),
        directory.focused_address().map(|a| a.thread),
        rows,
    );
}

fn open_selector(
    handles: &OverlayHandles,
    current: String,
    current_thread: Option<ThreadId>,
    rows: SelectorRows,
) {
    let ids: Rc<RefCell<HashMap<String, SelectorTarget>>> = Rc::new(RefCell::new(HashMap::new()));
    let reveal = Rc::new(Cell::new(false));
    let initial = rows.items(&ids, &current, current_thread, reveal.get(), Utc::now());
    let select = Rc::new(RefCell::new(FilterableSelect::new(
        initial,
        handles.chrome.select.clone(),
    )));
    select.borrow_mut().set_literal_search(true);
    select
        .borrow()
        .select_matching(|item| item.marker.is_some());
    let focus = select.borrow().focus_target();
    {
        let mut sel = select.borrow_mut();
        // A project can hold many sessions, so show the vertical scroll bar.
        sel.set_show_scrollbar(true);
        sel.set_scope_sigil(TAG_SCOPE_SIGIL);
        // Keep enough of the prompt to recognize a session, even when metadata
        // needs clipping in a narrow overlay or beside a long host name.
        sel.set_label_reserve(24);
        let ids_c = Rc::clone(&ids);
        let request_c = Rc::clone(&handles.session_request);
        let stack_c = Rc::clone(&handles.stack);
        let editor_c = Rc::clone(&handles.editor);
        sel.on_confirm = Some(Box::new(move |ctx, item| {
            let Some(session_id) = ids_c.borrow().get(&item.filter_key).cloned() else {
                return;
            };
            // The frontend decides whether selecting the current target is a
            // no-op or an explicit retry of a refused attachment.
            *request_c.borrow_mut() = Some(session_id.request());
            // A confirmed pick is terminal: tear the whole stack down
            // (palette included) back to the transcript. Cancel below uses
            // `close_top`, which returns to the palette underneath.
            close_all(&stack_c, ctx, &editor_c);
        }));
        let stack_cancel = Rc::clone(&handles.stack);
        let editor_cancel = Rc::clone(&handles.editor);
        sel.on_cancel = Some(Box::new(move |ctx| {
            close_top(&stack_cancel, ctx, &editor_cancel)
        }));
    }
    let selector = Rc::new(RefCell::new(SessionSelector {
        deletion: Rc::clone(&handles.deletion),
        select: Rc::clone(&select),
        ids: Rc::clone(&ids),
        rows: rows.clone(),
        reveal: Rc::clone(&reveal),
        current: current.clone(),
        current_thread,
        window: None,
    }));
    let window = push_window(
        &handles.stack,
        &handles.chrome,
        "Switch thread · loading previews",
        subtitle(false),
        to_widget_ref(Rc::clone(&selector)),
        focus,
        OverlayPlacement::Large,
    );
    selector.borrow_mut().window = Some(Rc::downgrade(&window));
    *handles.session_scan.borrow_mut() = Some(SessionScan {
        select,
        current,
        current_thread,
        ids,
        rows,
        reveal,
        window: Some(window),
    });
}

/// The selector widget: the list, and what the archived toggle needs to
/// rebuild it in place.
///
/// It wraps the [`FilterableSelect`] rather than replacing it, for the chords
/// the select has no hooks for. Everything else (typing, navigation, Enter,
/// Esc) falls through to the select underneath, which still owns them.
pub(crate) struct SessionSelector {
    deletion: Rc<RefCell<Option<crate::interactive::DeletionRequest>>>,
    select: Rc<RefCell<FilterableSelect>>,
    ids: Rc<RefCell<HashMap<String, SelectorTarget>>>,
    rows: SelectorRows,
    reveal: Rc<Cell<bool>>,
    current: String,
    current_thread: Option<ThreadId>,
    /// The window frame, for the subtitle the toggle rewrites. `None` until
    /// the push that creates it returns. The frame owns this widget, so the
    /// back-reference must not retain it and its previews after closing.
    window: Option<Weak<RefCell<OverlayWindow>>>,
}

impl SessionSelector {
    /// Rebuild the rows for the current setting of the toggle, keeping the
    /// highlight on the row it was on when that row survives.
    ///
    /// From the retained source rows, so revealing starts no read. A preview
    /// batch still to arrive fills in behind this through
    /// [`extend_session_scan`], which reads the same flag.
    fn rebuild(&self, now: DateTime<Utc>) {
        let was = self
            .select
            .borrow()
            .selected()
            .and_then(|item| self.ids.borrow().get(&item.filter_key).cloned());
        let items = self.rows.items(
            &self.ids,
            &self.current,
            self.current_thread,
            self.reveal.get(),
            now,
        );
        {
            let select = self.select.borrow();
            select.set_items(items);
            if let Some(target) = was {
                select.select_matching(|item| {
                    self.ids.borrow().get(&item.filter_key) == Some(&target)
                });
            }
        }
        if let Some(window) = self.window.as_ref().and_then(Weak::upgrade) {
            window.borrow_mut().subtitle = subtitle(self.reveal.get());
        }
    }
}

impl Widget for SessionSelector {
    fn draw(&mut self, ctx: &DrawContext) -> Surface {
        // The select is drawn as a child so both identities stay on the focus
        // path: returning its surface bare would let the caller re-stamp it
        // with this widget's identity and drop the select, and its Enter and
        // Esc with it.
        let mut surface = Surface::with_size(ctx.max.size());
        surface.children.push(SubSurface {
            origin: RelativePoint { row: 0, col: 0 },
            surface: draw_widget(&to_widget_ref(Rc::clone(&self.select)), ctx),
            z_index: 0,
        });
        surface
    }

    fn capture_event(&mut self, ctx: &mut EventContext, event: &Event) {
        let Event::KeyPress(key) = event else {
            return;
        };
        if action_matches(key, ACTION_THREAD_TOGGLE_ARCHIVED) {
            self.reveal.set(!self.reveal.get());
            self.rebuild(Utc::now());
            ctx.consume_and_redraw();
        } else if action_matches(key, ACTION_THREAD_DELETE)
            || action_matches(key, ACTION_SESSION_DELETE)
        {
            if let Some(target) = self
                .select
                .borrow()
                .selected()
                .and_then(|item| self.ids.borrow().get(&item.filter_key).cloned())
                && let Some(id) = target.thread
            {
                *self.deletion.borrow_mut() = Some(crate::interactive::DeletionRequest {
                    session: target.session,
                    thread: action_matches(key, ACTION_THREAD_DELETE).then_some(id),
                    confirm: None,
                });
            }
            ctx.consume_and_redraw();
        }
    }

    fn wants_events(&self) -> bool {
        true
    }
}

/// Enrich directory rows in place, preserving the selected row and scroll.
/// Retain hidden previews too, so archive reveal never requests another read.
pub(crate) fn extend_session_scan(
    scan: &SessionScan,
    previews: &[SessionPreview],
    now: DateTime<Utc>,
) {
    scan.rows.previews.borrow_mut().extend_from_slice(previews);
    // Preview enrichment does not change membership. Enumerate the flattened
    // rows, not sessions, so update_item can preserve cursor and scroll anchors
    // even as each row's search corpus changes.
    let items = scan.rows.items(
        &scan.ids,
        &scan.current,
        scan.current_thread,
        scan.reveal.get(),
        now,
    );
    let select = scan.select.borrow();
    for (index, item) in items.into_iter().enumerate() {
        let session = &scan.ids.borrow()[&item.filter_key].session;
        if previews
            .iter()
            .any(|preview| preview.session_id == *session)
        {
            select.update_item(index, item);
        }
    }
}

/// Build selector rows from the client-side directory snapshot. The directory
/// supplies fallback rows until previews arrive. Prompt text enriches both
/// the label and the search corpus without changing the routing identity.
fn build_items(
    ids: &Rc<RefCell<HashMap<String, SelectorTarget>>>,
    source: &SelectorRows,
    current: (&str, Option<ThreadId>),
    reveal: bool,
    now: DateTime<Utc>,
) -> Vec<SelectItem> {
    let rows = &source.rows;
    let labels = &source.labels;
    let hosts = &source.hosts;
    let previews = source.previews.borrow();
    let previews: HashMap<_, _> = previews
        .iter()
        .map(|p| (p.session_id.as_str(), p))
        .collect();
    let mut ids = ids.borrow_mut();
    ids.clear();
    let mut items = Vec::new();
    for row in rows {
        let preview = previews.get(row.id.as_str()).copied();
        let Some((first, rest)) = row.threads.split_first() else {
            if shown(row, current.0, reveal) {
                let item = build_item(row, hosts, preview, current.0, now);
                ids.insert(
                    item.filter_key.clone(),
                    SelectorTarget {
                        session: row.id.clone(),
                        thread: None,
                    },
                );
                items.push(item);
            }
            continue;
        };
        let is_current = |id| row.id == current.0 && current.1.unwrap_or(first.id) == id;
        let visible = |thread: &aj_wire::ThreadSummary| {
            reveal || !(row.archived || thread.archived) || is_current(thread.id)
        };
        let visible_child = rest.iter().any(visible);
        let mut own = row.clone();
        for (index, thread) in row.threads.iter().enumerate() {
            if !visible(thread) && !(index == 0 && visible_child) {
                continue;
            }
            own.working = thread.working;
            own.live = thread.live;
            own.archived = row.archived || thread.archived;
            own.last_activity = thread.last_activity;
            let mut item = build_item(
                &own,
                hosts,
                if index == 0 { preview } else { None },
                "",
                now,
            );
            if thread.interrupted && !row.unreachable {
                item.columns[1] = SelectColumn::new("interrupted");
            }
            let label = labels.label(thread.id);
            item.filter_key
                .push_str(&format!(" #{label} {}", thread.id));
            if index != 0 {
                if let Some(tag) = &thread.tag {
                    item.filter_key.push_str(&format!(" {}", one_line(tag)));
                }
                item.label = format!(
                    "  ↳ #{label}{}",
                    thread
                        .tag
                        .as_deref()
                        .map(|tag| format!(" {}", one_line(tag)))
                        .unwrap_or_default()
                );
                item.prefix = Some(truncate_chars(
                    &item.label,
                    TAG_COLUMN_MAX_CHARS + label.len(),
                ));
                let session_label = row
                    .tag
                    .as_deref()
                    .map(one_line)
                    .or_else(|| preview.map(format_primary))
                    .unwrap_or_else(|| {
                        session_label(
                            session_label_source(&row.id, row.host.as_deref()),
                            FALLBACK_LABEL_MAX_CHARS,
                        )
                    });
                item.label = format!(
                    "in {}",
                    truncate_chars(&session_label, FALLBACK_LABEL_MAX_CHARS)
                );
                item.scope_key = thread.tag.as_deref().map(one_line);
                if let Some(prompt) = preview.and_then(|p| p.first_user_message.as_deref()) {
                    item.filter_key.push_str(&format!(" {prompt}"));
                }
            } else if let Some(preview) = preview
                && !rest.is_empty()
            {
                // These counts cover the session, not only its original thread.
                item.columns[3] = SelectColumn::new(if preview.message_count == 1 {
                    "session msg"
                } else {
                    "session msgs"
                });
            }
            if is_current(thread.id) {
                item = item.with_marker(FOCUS_MARKER.chars().next().expect("focus marker"));
            }
            ids.insert(
                item.filter_key.clone(),
                SelectorTarget {
                    session: row.id.clone(),
                    thread: Some(thread.id),
                },
            );
            items.push(item);
        }
    }
    if rows.iter().any(|row| row.threads.len() > 1) {
        // Prefixes are right-aligned by the select widget. A hierarchy needs
        // a shared left edge so each child is visibly indented from its group.
        for item in &mut items {
            item.columns
                .insert(0, SelectColumn::new(item.prefix.take().unwrap_or_default()));
        }
    }
    items
}

/// Whether a directory row is listed. Archived rows hide unless revealed, and
/// the session the user is in stays listed whatever its bit says.
fn shown(row: &SessionSummary, current: &str, reveal: bool) -> bool {
    reveal || !row.archived || row.id == current
}

/// Build one row from the fields an enumeration is allowed to carry, plus the
/// preview once its host has answered. The complete id remains the confirm
/// value and filter corpus even when its host qualifier is removed for display.
fn build_item(
    row: &SessionSummary,
    hosts: &[DirectoryHost],
    preview: Option<&SessionPreview>,
    current: &str,
    now: DateTime<Utc>,
) -> SelectItem {
    let tag = row.tag.as_deref().map(one_line);
    let host = row.host.as_deref().map(|id| {
        let label = hosts
            .iter()
            .find(|host| host.id.as_deref() == Some(id))
            .and_then(host_label)
            .unwrap_or(id);
        one_line(label)
    });
    let label = match preview {
        Some(preview) => format_primary(preview),
        None => session_label(
            session_label_source(&row.id, row.host.as_deref()),
            FALLBACK_LABEL_MAX_CHARS,
        ),
    };
    let tag_key = tag.as_deref().unwrap_or("");
    let host_key = host.as_deref().unwrap_or("");
    let mut filter_key = format!("{tag_key} {} {host_key}", row.id);
    if let Some(prompt) = preview.and_then(|preview| preview.first_user_message.as_deref()) {
        filter_key = format!("{prompt} {filter_key}");
    }
    // The directory snapshot owns archive state, not a preview read racing
    // an archive command.
    let item = SelectItem::new(label, filter_key)
        .with_columns(session_columns(row, host.as_deref(), preview, now))
        .with_strikethrough(row.archived);
    decorate_row(item, tag, row.id == current)
}

/// The row's textual state. Unreachable and working keep the
/// sidebar's priority, then this surface distinguishes a live session from a
/// cold idle one. The sidebar's remaining state is unseen output instead, so
/// its [`crate::sidebar::RowStatus`] is not this formatter's vocabulary.
fn session_state(row: &SessionSummary) -> &'static str {
    if row.unreachable {
        "unreachable"
    } else if row.working {
        "working"
    } else if row.live {
        "live"
    } else {
        "idle"
    }
}

fn session_columns(
    row: &SessionSummary,
    host: Option<&str>,
    preview: Option<&SessionPreview>,
    now: DateTime<Utc>,
) -> Vec<SelectColumn> {
    // Empty host fields reserve no space when every row is local or direct,
    // but keep metadata aligned if a directory row has no host label.
    let mut columns = vec![
        SelectColumn::new(host.unwrap_or("")),
        SelectColumn::new(session_state(row)),
    ];
    columns.extend(match preview {
        Some(preview) => log_columns(preview, now),
        None => vec![
            SelectColumn::new("").with_gap_after(1),
            SelectColumn::new(""),
            SelectColumn::new(""),
            SelectColumn::new(format!("last {}", format_age(now, row.last_activity))),
        ],
    });
    columns
}

/// Give each row its current marker and scoped tag column. Tags are folded to
/// one line before display and filtering so stored control characters cannot
/// reach the terminal, and the scoped query matches the displayed text.
fn decorate_row(item: SelectItem, tag: Option<String>, is_current: bool) -> SelectItem {
    let mut item = item;
    if is_current {
        item = item.with_marker(FOCUS_MARKER.chars().next().expect("focus marker"));
    }
    match tag {
        Some(tag) => item
            .with_prefix(truncate_chars(&tag, TAG_COLUMN_MAX_CHARS))
            .with_scope_key(tag),
        None => item,
    }
}

/// The footer. Enter and Esc are the widget's built-in keys (not rebindable
/// actions), so they keep the fixed convention. Only the labels resolve
/// through the keybinding data.
///
/// The toggle hint names what the chord would show, not the state the list is
/// in, so the footer reads as the offer it is.
fn subtitle(reveal: bool) -> String {
    let confirm = confirm_key_label();
    let close = close_key_label();
    let toggle = action_shortcut(ACTION_THREAD_TOGGLE_ARCHIVED)
        .expect("aj.thread.toggle_archived has a default chord");
    let offer = if reveal { "hide" } else { "show" };
    let thread = action_shortcut(ACTION_THREAD_DELETE).expect("thread delete shortcut");
    let session = action_shortcut(ACTION_SESSION_DELETE).expect("session delete shortcut");
    format!(
        "{confirm} switch · {toggle} {offer} archived · {thread} delete thread · {session} delete session · {close} close"
    )
}

/// The trailing preview shows the first prompt line. The row widget clips it
/// to the space left after metadata. Search retains the entire prompt.
fn format_primary(preview: &SessionPreview) -> String {
    let raw = preview
        .first_user_message
        .as_deref()
        .unwrap_or("(no user message yet)");
    one_line(raw.lines().next().unwrap_or(raw))
}

/// Inline labels stay beside their values. Counts and units occupy separate
/// cells so the numbers align even when the unit is singular.
fn log_columns(preview: &SessionPreview, now: DateTime<Utc>) -> Vec<SelectColumn> {
    vec![
        SelectColumn::new(preview.message_count.to_string())
            .with_alignment(TextAlign::Right)
            .with_gap_after(1),
        SelectColumn::new(if preview.message_count == 1 {
            "msg"
        } else {
            "msgs"
        }),
        SelectColumn::new(format!(
            "created {}",
            format_created(now, preview.created_at)
        )),
        SelectColumn::new(format!("last {}", format_age(now, preview.last_message_at))),
    ]
}

/// Render `then` as a coarse age relative to `now`: `now / 5m / 3h / 2d /
/// 4w / 6mo / 2y`. The bucket boundaries are deliberately fuzzy.
pub(crate) fn format_age(now: DateTime<Utc>, then: DateTime<Utc>) -> String {
    let secs = now.signed_duration_since(then).num_seconds().max(0);
    let mins = secs / 60;
    let hours = mins / 60;
    let days = hours / 24;
    let weeks = days / 7;
    let months = days / 30;
    let years = days / 365;
    if secs < 60 {
        "now".to_string()
    } else if mins < 60 {
        format!("{mins}m")
    } else if hours < 24 {
        format!("{hours}h")
    } else if days < 7 {
        format!("{days}d")
    } else if weeks < 4 {
        format!("{weeks}w")
    } else if months < 12 {
        format!("{months}mo")
    } else {
        format!("{years}y")
    }
}

/// Render `created` as an adaptive absolute date relative to `now`:
/// clock-only for the same calendar day (`14:22`), month + day for the
/// same year (`May 8`), month + day + year otherwise (`May 8 2024`). Both
/// arguments are UTC, matching the UTC session-id mint format.
fn format_created(now: DateTime<Utc>, created: DateTime<Utc>) -> String {
    if now.date_naive() == created.date_naive() {
        created.format("%H:%M").to_string()
    } else if now.year() == created.year() {
        created.format("%b %-d").to_string()
    } else {
        created.format("%b %-d %Y").to_string()
    }
}

/// Truncate to `max` characters (not bytes), appending an ellipsis when
/// cut.
pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    let cut = max.saturating_sub(1).min(chars.len());
    let mut s: String = chars[..cut].iter().collect();
    s.push('\u{2026}');
    s
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    fn snapshot_rows(
        rows: &[SessionSummary],
        hosts: &[DirectoryHost],
        previews: &[SessionPreview],
    ) -> SelectorRows {
        SelectorRows {
            labels: crate::sidebar::ThreadLabels::new(rows),
            rows: rows.to_vec(),
            hosts: hosts.to_vec(),
            previews: Rc::new(RefCell::new(previews.to_vec())),
        }
    }

    fn open_snapshot(
        handles: &OverlayHandles,
        current: String,
        current_thread: Option<ThreadId>,
        rows: &[SessionSummary],
        hosts: &[DirectoryHost],
    ) {
        open_selector(
            handles,
            current,
            current_thread,
            snapshot_rows(rows, hosts, &[]),
        );
    }

    fn thread(id: ThreadId, tag: Option<&str>, archived: bool) -> aj_wire::ThreadSummary {
        aj_wire::ThreadSummary {
            working_directory: None,
            id,
            parent: None,
            tag: tag.map(str::to_string),
            archived,
            live: false,
            working: false,
            last_turn: None,
            interrupted: false,
            last_seq: None,
            last_activity: Utc::now() - Duration::minutes(3),
        }
    }

    fn family(id: &str) -> SessionSummary {
        SessionSummary {
            threads: vec![
                thread(ThreadId::from_u128(3), Some("topic"), false),
                thread(ThreadId::from_u128(9), None, false),
                aj_wire::ThreadSummary {
                    working: true,
                    ..thread(ThreadId::from_u128(12), Some("retry"), false)
                },
            ],
            working: true,
            ..directory_row(id, Some("topic"), Some("lab"), Duration::minutes(1))
        }
    }

    fn selected_target(scan: &SessionScan) -> SelectorTarget {
        scan.ids.borrow()[&scan.select.borrow().selected().unwrap().filter_key].clone()
    }

    #[test]
    fn project_views_keep_attached_sessions_and_disambiguate_against_hidden_rows() {
        use aj_app::{chat::ChatState, directory::SessionDirectory};
        let chat = || {
            Rc::new(RefCell::new(ChatState::new(
                aj_agent::events::AgentSettings {
                    context_window: 0,
                    provider: "scripted".into(),
                    model_id: "scripted".into(),
                    thinking: "off".into(),
                    thinking_display: "default".into(),
                    speed: "standard".into(),
                    verbosity: "default".into(),
                },
            )))
        };
        let mut local = family("local");
        let visible = ThreadId::from_u128(0xa_1234_5678);
        local.threads[1].id = visible;
        let mut hidden = directory_row("hidden", Some("foreign"), None, Duration::zero());
        hidden.other_project = true;
        hidden.threads = vec![thread(ThreadId::from_u128(0xb_1234_5678), None, false)];
        let mut held = directory_row("held", Some("explicit"), None, Duration::zero());
        held.other_project = true;
        let mut directory = SessionDirectory::new("held".into(), chat());
        let _ = directory.apply(aj_wire::Frame::List {
            sessions: vec![held, local, hidden],
            hosts: vec![],
        });
        directory.focus_thread(
            &ThreadAddress {
                session: "local".into(),
                thread: visible,
            },
            chat,
        );
        let sidebar = crate::sidebar::rows_for_threads(&directory, true);
        assert!(sidebar.iter().any(|row| row.id == "held"));
        assert!(!sidebar.iter().any(|row| row.id == "hidden"));
        assert_eq!(
            sidebar
                .iter()
                .find(|row| row.thread == Some(visible))
                .unwrap()
                .thread_digits,
            9
        );

        let handles = OverlayHandles::for_tests();
        open_session_selector(&handles, &directory);
        let scan = handles.session_scan.borrow_mut().take().unwrap();
        assert_eq!(scan.session_ids(), ["held", "local"]);
        assert_eq!(selected_target(&scan).thread, Some(visible));
        let rendered = drawn_rows(&handles).join("\n");
        println!("{rendered}");
        assert!(
            rendered.contains("#a12345678")
                && rendered.contains("explicit")
                && !rendered.contains("foreign"),
            "{rendered}"
        );
    }

    #[test]
    fn deletion_chords_only_preview_the_highlighted_target() {
        use vaxis::key::{Key, Modifiers};

        let handles = OverlayHandles::for_tests();
        open_snapshot(
            &handles,
            "first".into(),
            Some(ThreadId::from_u128(9)),
            &[family("first"), family("second")],
            &[],
        );
        let scan = handles.session_scan.borrow_mut().take().unwrap();
        scan.select.borrow().select_matching(|item| {
            let ids = scan.ids.borrow();
            let target = &ids[&item.filter_key];
            target.session == "second" && target.thread == Some(ThreadId::from_u128(12))
        });
        let widget = Rc::clone(&scan.window.as_ref().unwrap().borrow().child);
        for (code, thread) in [('d', Some(ThreadId::from_u128(12))), ('x', None)] {
            let key = Key {
                codepoint: u32::from(code),
                mods: Modifiers::CTRL,
                ..Key::default()
            };
            widget
                .borrow_mut()
                .capture_event(&mut EventContext::new(), &Event::KeyPress(key));
            let request = handles.deletion.borrow_mut().take().unwrap();
            assert_eq!(request.session, "second");
            assert_eq!(request.thread, thread);
            assert!(request.confirm.is_none());
            assert!(handles.session_request.borrow().is_none());
        }
    }

    #[test]
    fn stored_threads_route_and_mark_exact_addresses_across_sessions() {
        for session in ["first", "second"] {
            for id in [3, 9, 12].map(ThreadId::from_u128) {
                let handles = OverlayHandles::for_tests();
                open_snapshot(
                    &handles,
                    session.into(),
                    Some(id),
                    &[family("first"), family("second")],
                    &[],
                );
                let scan = handles.session_scan.borrow_mut().take().unwrap();
                assert_eq!(scan.session_ids(), ["first", "second"]);
                assert_eq!(
                    selected_target(&scan),
                    SelectorTarget {
                        session: session.into(),
                        thread: Some(id)
                    }
                );
                let items = scan
                    .rows
                    .items(&scan.ids, session, Some(id), false, Utc::now());
                assert_eq!(items.iter().filter(|item| item.marker.is_some()).count(), 1);
                assert_eq!(
                    items
                        .iter()
                        .map(|item| scan.ids.borrow()[&item.filter_key].thread.unwrap())
                        .collect::<Vec<_>>(),
                    [3, 9, 12, 3, 9, 12].map(ThreadId::from_u128)
                );
                let picked = scan.select.borrow().selected().unwrap();
                scan.select.borrow_mut().on_confirm.as_mut().unwrap()(
                    &mut EventContext::new(),
                    &picked,
                );
                assert!(
                    matches!(handles.session_request.borrow().as_ref(), Some(SessionRequest::ResumeThread(address)) if address.session == session && address.thread == id)
                );
                assert!(!handles.stack.borrow().is_open());
            }
        }
    }

    #[test]
    fn a_session_without_bound_identity_preselects_its_original_thread() {
        let handles = OverlayHandles::for_tests();
        let mut current = family("current");
        // Directory order, not the smallest id, determines the default.
        current.threads[0].id = ThreadId::from_u128(30);
        current.archived = true;
        open_snapshot(
            &handles,
            "current".into(),
            None,
            &[family("other"), current],
            &[],
        );
        let scan = handles.session_scan.borrow_mut().take().unwrap();
        assert_eq!(
            selected_target(&scan),
            SelectorTarget {
                session: "current".into(),
                thread: Some(ThreadId::from_u128(30))
            }
        );
    }

    #[test]
    fn branch_archive_rules_retain_only_current_and_required_group_context() {
        let ids = Rc::new(RefCell::new(HashMap::new()));
        let mut row = family("session");
        row.threads
            .iter_mut()
            .find(|b| b.id == ThreadId::from_u128(3))
            .unwrap()
            .archived = true;
        row.threads
            .iter_mut()
            .find(|b| b.id == ThreadId::from_u128(12))
            .unwrap()
            .archived = true;
        let targets = |row: &SessionSummary, current, reveal| {
            build_items(
                &ids,
                &snapshot_rows(std::slice::from_ref(row), &[], &[]),
                current,
                reveal,
                Utc::now(),
            )
            .iter()
            .map(|item| {
                (
                    ids.borrow()[&item.filter_key].thread.unwrap(),
                    item.strikethrough,
                    item.marker.is_some(),
                )
            })
            .collect::<Vec<_>>()
        };
        assert_eq!(
            targets(&row, ("other", None), false),
            [
                (ThreadId::from_u128(3), true, false),
                (ThreadId::from_u128(9), false, false)
            ]
        );
        assert_eq!(
            targets(&row, ("session", Some(ThreadId::from_u128(12))), false),
            [
                (ThreadId::from_u128(3), true, false),
                (ThreadId::from_u128(9), false, false),
                (ThreadId::from_u128(12), true, true)
            ]
        );
        row.archived = true;
        assert!(targets(&row, ("other", None), false).is_empty());
        assert_eq!(
            targets(&row, ("session", Some(ThreadId::from_u128(12))), false),
            [
                (ThreadId::from_u128(3), true, false),
                (ThreadId::from_u128(12), true, true)
            ]
        );
        assert_eq!(
            targets(&row, ("session", Some(ThreadId::from_u128(3))), false),
            [(ThreadId::from_u128(3), true, true)]
        );
        assert_eq!(
            targets(&row, ("other", None), true),
            [
                (ThreadId::from_u128(3), true, false),
                (ThreadId::from_u128(9), true, false),
                (ThreadId::from_u128(12), true, false)
            ]
        );
    }

    #[test]
    fn archive_toggle_and_enrichment_keep_the_selected_thread_after_indices_shift() {
        use vaxis::key::{Key, Modifiers};
        let handles = OverlayHandles::for_tests();
        let mut row = family("session");
        row.archived = true;
        open_snapshot(
            &handles,
            "session".into(),
            Some(ThreadId::from_u128(12)),
            &[row],
            &[],
        );
        let scan = handles.session_scan.borrow_mut().take().unwrap();
        let widget = Rc::clone(&scan.window.as_ref().unwrap().borrow().child);
        for expected_count in [3, 2, 3] {
            widget.borrow_mut().capture_event(
                &mut EventContext::new(),
                &Event::KeyPress(Key {
                    codepoint: u32::from('t'),
                    mods: Modifiers::CTRL,
                    ..Key::default()
                }),
            );
            assert_eq!(scan.select.borrow().visible_labels().len(), expected_count);
            extend_session_scan(
                &scan,
                &[preview(
                    "session",
                    Some("updated prompt"),
                    42,
                    Duration::hours(1),
                )],
                Utc::now(),
            );
            assert_eq!(
                selected_target(&scan),
                SelectorTarget {
                    session: "session".into(),
                    thread: Some(ThreadId::from_u128(12))
                }
            );
            assert!(
                scan.select
                    .borrow()
                    .selected()
                    .unwrap()
                    .filter_key
                    .contains("updated prompt")
            );
        }
    }

    #[test]
    fn grouped_preview_enrichment_preserves_thread_and_scroll() {
        let handles = OverlayHandles::for_tests();
        let rows: Vec<_> = (0..20).map(|i| family(&format!("s{i:02}"))).collect();
        open_snapshot(
            &handles,
            "s15".into(),
            Some(ThreadId::from_u128(12)),
            &rows,
            &[],
        );
        let scan = handles.session_scan.borrow_mut().take().unwrap();
        let before = drawn_rows(&handles);
        let anchor = before
            .iter()
            .position(|line| line.contains("s16"))
            .unwrap_or_else(|| panic!("{}", before.join("\n")));
        for session in ["s00", "s15", "s04"] {
            extend_session_scan(
                &scan,
                &[preview(
                    session,
                    Some(&format!("prompt {session}")),
                    42,
                    Duration::hours(1),
                )],
                Utc::now(),
            );
            assert_eq!(
                selected_target(&scan),
                SelectorTarget {
                    session: "s15".into(),
                    thread: Some(ThreadId::from_u128(12))
                }
            );
            assert_eq!(
                drawn_rows(&handles)
                    .iter()
                    .position(|line| line.contains("s16")),
                Some(anchor)
            );
        }
        let picked = scan.select.borrow().selected().unwrap();
        for text in ["prompt s15", "topic", "lab", "#0000000c", "retry"] {
            assert!(
                picked.filter_key.contains(text),
                "{text}: {}",
                picked.filter_key
            );
        }
        assert_eq!(picked.scope_key.as_deref(), Some("retry"));
        assert!(!metadata_text(&picked).contains("42"));
    }

    #[test]
    fn thread_search_matches_ids_tags_and_containing_session_context() {
        use vaxis::key::Key;
        use vaxis::vxfw::Phase;
        for query in [
            "#",
            "#retry",
            "retry",
            "0000000c",
            "topic",
            "lab",
            "session",
            "authentication",
        ] {
            let handles = OverlayHandles::for_tests();
            open_snapshot(
                &handles,
                "session".into(),
                Some(ThreadId::from_u128(12)),
                &[family("session")],
                &[],
            );
            let scan = handles.session_scan.borrow_mut().take().unwrap();
            extend_session_scan(
                &scan,
                &[preview(
                    "session",
                    Some("fix authentication"),
                    42,
                    Duration::hours(1),
                )],
                Utc::now(),
            );
            let focus = Rc::clone(&handles.stack.borrow().top().unwrap().focus);
            for c in query.chars() {
                let mut ctx = EventContext::new();
                ctx.phase = Phase::AtTarget;
                focus.borrow_mut().handle_event(
                    &mut ctx,
                    &Event::KeyPress(Key {
                        codepoint: u32::from(c),
                        text: Some(c.to_string().into()),
                        ..Key::default()
                    }),
                );
            }
            if query == "retry" {
                let lines = drawn_rows(&handles).join("\n");
                println!("{lines}");
                assert!(
                    lines.contains("in topic"),
                    "filtered result keeps its session context: {lines}"
                );
            }
            if query == "#" {
                assert!(
                    !scan
                        .select
                        .borrow()
                        .select_matching(|item| scan.ids.borrow()[&item.filter_key].thread
                            == Some(ThreadId::from_u128(9))),
                    "bare # keeps listing only tagged rows"
                );
            }
            assert!(
                scan.select
                    .borrow()
                    .select_matching(|item| scan.ids.borrow()[&item.filter_key].thread
                        == Some(ThreadId::from_u128(12))),
                "{query}"
            );
        }
    }

    #[test]
    fn interrupted_threads_render_without_losing_filter_context_or_current_archived_row() {
        use vaxis::key::Key;
        use vaxis::vxfw::Phase;

        let mut session = family("session");
        for thread in &mut session.threads {
            thread.interrupted = thread.id != ThreadId::from_u128(12);
            thread.archived = thread.id == ThreadId::from_u128(9);
            thread.live = thread.id == ThreadId::from_u128(9);
        }
        let handles = OverlayHandles::for_tests();
        open_snapshot(
            &handles,
            "session".into(),
            Some(ThreadId::from_u128(9)),
            &[session.clone()],
            &[],
        );
        let scan = handles.session_scan.borrow_mut().take().unwrap();
        let lines = drawn_rows(&handles);
        println!("{}", lines.join("\n"));
        let main = lines
            .iter()
            .find(|line| line.contains("topic") && !line.contains('↳'))
            .unwrap();
        let current = lines
            .iter()
            .find(|line| line.contains("↳ #00000009"))
            .unwrap();
        let working = lines
            .iter()
            .find(|line| line.contains("↳ #0000000c"))
            .unwrap();
        assert!(main.contains("interrupted"), "{main}");
        assert!(
            current.contains("interrupted") && current.contains(FOCUS_MARKER),
            "{current}"
        );
        assert!(
            working.contains("working") && !working.contains("interrupted"),
            "{working}"
        );
        assert_eq!(selected_target(&scan).thread, Some(ThreadId::from_u128(9)));

        let focus = Rc::clone(&handles.stack.borrow().top().unwrap().focus);
        for c in "9".chars() {
            let mut ctx = EventContext::new();
            ctx.phase = Phase::AtTarget;
            focus.borrow_mut().handle_event(
                &mut ctx,
                &Event::KeyPress(Key {
                    codepoint: u32::from(c),
                    text: Some(c.to_string().into()),
                    ..Key::default()
                }),
            );
        }
        let filtered = drawn_rows(&handles).join("\n");
        println!("{filtered}");
        assert!(
            filtered.contains("↳ #00000009")
                && filtered.contains("interrupted")
                && filtered.contains("in topic"),
            "{filtered}"
        );

        let ids = Rc::new(RefCell::new(HashMap::new()));
        let hidden = build_items(
            &ids,
            &snapshot_rows(&[session.clone()], &[], &[]),
            ("session", Some(ThreadId::from_u128(3))),
            false,
            Utc::now(),
        );
        assert_eq!(hidden.len(), 2, "interruption does not unarchive a thread");
        session.unreachable = true;
        let items = build_items(
            &ids,
            &snapshot_rows(&[session], &[], &[]),
            ("session", Some(ThreadId::from_u128(9))),
            true,
            Utc::now(),
        );
        assert!(
            items
                .iter()
                .all(|item| metadata_text(item).contains("unreachable")
                    && !metadata_text(item).contains("interrupted"))
        );
    }

    #[test]
    fn grouped_threads_render_hierarchy_and_branch_local_state() {
        let handles = OverlayHandles::for_tests();
        open_snapshot(
            &handles,
            "session".into(),
            Some(ThreadId::from_u128(12)),
            &[family("session")],
            &[],
        );
        let scan = handles.session_scan.borrow_mut().take().unwrap();
        extend_session_scan(
            &scan,
            &[preview(
                "session",
                Some("fix authentication"),
                42,
                Duration::hours(1),
            )],
            Utc::now(),
        );
        let window = Rc::clone(&handles.stack.borrow().top().unwrap().widget);
        let surface = window
            .borrow_mut()
            .draw(&crate::test_support::draw_ctx(140, Some(20)));
        let lines = crate::test_support::rows(&surface);
        println!("{}", lines.join("\n"));
        let main = lines
            .iter()
            .find(|line| line.contains("fix authentication"))
            .unwrap();
        let unnamed = lines
            .iter()
            .find(|line| line.contains("  ↳ #00000009"))
            .unwrap();
        let named = lines
            .iter()
            .find(|line| line.contains("  ↳ #0000000c retry"))
            .unwrap();
        assert!(
            main.contains("topic") && main.contains("idle") && main.contains("42 session msgs"),
            "{main}"
        );
        assert!(!main.contains("working") && !main.contains(FOCUS_MARKER));
        assert!(
            named.contains("working") && named.contains(FOCUS_MARKER),
            "{named}"
        );
        assert!(
            unnamed.contains("idle") && !unnamed.contains(FOCUS_MARKER),
            "{unnamed}"
        );
        for child in [unnamed, named] {
            assert!(!child.contains("msgs") && !child.contains("42") && !child.contains("created"));
            assert!(
                child.find('↳').unwrap() < child.find("lab").unwrap(),
                "{child}"
            );
        }
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Switch thread · loading previews"))
        );
        scan.finish(false);
        assert_eq!(
            scan.window.as_ref().unwrap().borrow().title,
            "Switch thread"
        );
        scan.finish(true);
        assert_eq!(
            scan.window.as_ref().unwrap().borrow().title,
            "Switch thread · preview search incomplete"
        );
    }

    fn preview(
        session_id: &str,
        first_user: Option<&str>,
        count: usize,
        age: Duration,
    ) -> SessionPreview {
        let now = Utc::now();
        let last = now - age;
        SessionPreview {
            session_id: session_id.to_string(),
            modified: last,
            created_at: last,
            last_message_at: last,
            message_count: count,
            first_user_message: first_user.map(|s| s.to_string()),
            tag: None,
            archived: false,
        }
    }

    fn directory_row(
        id: &str,
        tag: Option<&str>,
        host: Option<&str>,
        age: Duration,
    ) -> SessionSummary {
        SessionSummary {
            other_project: false,
            threads: Vec::new(),
            id: id.to_string(),
            live: false,
            working: false,
            last_seq: None,
            last_activity: Utc::now() - age,
            tag: tag.map(str::to_string),
            host: host.map(str::to_string),
            unreachable: false,
            archived: false,
        }
    }

    /// The same preview, labelled: what the scan produces for a session whose
    /// sidecar holds a tag.
    fn tagged(preview: SessionPreview, tag: &str) -> SessionPreview {
        SessionPreview {
            tag: Some(tag.to_string()),
            ..preview
        }
    }

    /// Matching directory and preview fixtures, without reading a session store.
    fn snapshot(previews: &[SessionPreview]) -> Vec<SessionSummary> {
        previews
            .iter()
            .map(|preview| SessionSummary {
                archived: preview.archived,
                last_activity: preview.last_message_at,
                ..directory_row(
                    &preview.session_id,
                    preview.tag.as_deref(),
                    None,
                    Duration::zero(),
                )
            })
            .collect()
    }

    fn preview_item(preview: &SessionPreview, is_current: bool, now: DateTime<Utc>) -> SelectItem {
        let rows = snapshot(std::slice::from_ref(preview));
        let current = if is_current {
            preview.session_id.as_str()
        } else {
            ""
        };
        build_item(&rows[0], &[], Some(preview), current, now)
    }

    fn scan_over(previews: Vec<SessionPreview>, current: &str) -> (SessionScan, OverlayHandles) {
        let handles = OverlayHandles::for_tests();
        open_snapshot(
            &handles,
            current.to_string(),
            None,
            &snapshot(&previews),
            &[],
        );
        let scan = handles
            .session_scan
            .borrow_mut()
            .take()
            .expect("open parked a scan");
        extend_session_scan(&scan, &previews, Utc::now());
        (scan, handles)
    }

    #[test]
    fn build_item_tags_the_current_row_and_indexes_both_prompt_and_id() {
        let p = preview(
            "2025-05-09",
            Some("debug the streaming protocol"),
            17,
            Duration::hours(3),
        );
        let current = preview_item(&tagged(p.clone(), "fix-auth"), true, Utc::now());
        assert!(current.label.contains("debug the streaming protocol"));
        assert_eq!(current.marker, Some('▌'));
        // The filter key carries the prompt, the label, and the id.
        assert!(current.filter_key.contains("debug the streaming protocol"));
        assert!(current.filter_key.contains("fix-auth"));
        assert!(current.filter_key.contains("2025-05-09"));

        let other = preview_item(&p, false, Utc::now());
        assert_eq!(other.marker, None);
        assert!(
            !other.filter_key.contains("fix-auth"),
            "an untagged row indexes no label: {}",
            other.filter_key,
        );
    }

    fn metadata_text(item: &SelectItem) -> String {
        item.columns
            .iter()
            .map(|column| column.text.as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The tag supplements the row rather than displacing anything: it takes a
    /// column of its own, the preview keeps the label, and the metadata column
    /// is the metadata alone. An untagged row carries no column at all, so an
    /// untagged project's list is unchanged.
    #[test]
    fn the_tag_is_a_column_of_its_own_beside_the_preview() {
        let p = preview(
            "2025-05-09",
            Some("debug the protocol"),
            42,
            Duration::hours(2),
        );
        let item = preview_item(&tagged(p.clone(), "fix-auth"), false, Utc::now());
        assert_eq!(item.prefix.as_deref(), Some("fix-auth"));
        assert_eq!(item.label, "debug the protocol");
        assert_eq!(item.scope_key.as_deref(), Some("fix-auth"));
        assert!(metadata_text(&item).starts_with("idle 42 msgs created "));

        let untagged = preview_item(&p, false, Utc::now());
        assert_eq!(untagged.prefix, None);
        assert_eq!(untagged.scope_key, None);
        assert_eq!(metadata_text(&untagged), metadata_text(&item));
    }

    #[test]
    fn a_directory_row_uses_the_directory_label_host_and_state() {
        let now = Utc::now();
        let mut row = directory_row(
            "host-a:2025-05-09-14-30-00-000",
            Some("fix-auth"),
            Some("host-a"),
            Duration::hours(2),
        );
        row.last_activity = now - Duration::hours(2);
        row.live = true;
        row.working = true;
        let hosts = vec![DirectoryHost {
            id: Some("host-a".to_string()),
            address: None,
            name: Some("Studio Left".to_string()),
            working_directory: None,
            unreachable: false,
        }];

        let item = build_item(&row, &hosts, None, &row.id, now);

        assert_eq!(item.prefix.as_deref(), Some("fix-auth"));
        assert_eq!(item.scope_key.as_deref(), Some("fix-auth"));
        assert_eq!(item.label, "14-30-00");
        assert_eq!(item.marker, Some('▌'));
        assert_eq!(metadata_text(&item), "Studio Left working last 2h",);
        assert!(item.filter_key.contains("fix-auth"));
        assert!(item.filter_key.contains("host-a:2025-05-09-14-30-00-000"));
        assert!(item.filter_key.contains("Studio Left"));
    }

    #[test]
    fn session_state_precedence_keeps_live_distinct_from_idle() {
        let base = directory_row("session", None, None, Duration::minutes(1));
        for (row, expected) in [
            (
                SessionSummary {
                    unreachable: true,
                    working: true,
                    live: true,
                    ..base.clone()
                },
                "unreachable",
            ),
            (
                SessionSummary {
                    working: true,
                    live: true,
                    ..base.clone()
                },
                "working",
            ),
            (
                SessionSummary {
                    live: true,
                    ..base.clone()
                },
                "live",
            ),
            (base, "idle"),
        ] {
            assert_eq!(session_state(&row), expected);
        }
    }

    #[test]
    fn archived_rows_obey_reveal_and_current_exemption() {
        let now = Utc::now();
        let mut current = directory_row("current", None, None, Duration::minutes(1));
        current.archived = true;
        current.last_activity = now - Duration::minutes(1);
        let mut other = directory_row("other", None, None, Duration::minutes(2));
        other.archived = true;
        other.last_activity = now - Duration::minutes(2);
        let ids = Rc::new(RefCell::new(HashMap::new()));
        let rows = snapshot_rows(&[current, other], &[], &[]);

        let hidden = rows.items(&ids, "current", None, false, now);
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].label, "current");
        assert_eq!(hidden[0].marker, Some('▌'));
        assert_eq!(
            metadata_text(&hidden[0]),
            "idle last 1m",
            "a plain-host row omits the host part",
        );

        let shown = rows.items(&ids, "current", None, true, now);
        assert_eq!(shown.len(), 2);
        assert!(
            shown
                .iter()
                .all(|item| metadata_text(item).starts_with("idle last "))
        );
    }

    #[test]
    fn a_snapshot_preselects_before_previews_arrive() {
        let handles = OverlayHandles::for_tests();
        open_snapshot(
            &handles,
            "current".to_string(),
            None,
            &[
                directory_row("other", None, None, Duration::minutes(1)),
                directory_row("current", None, None, Duration::minutes(2)),
            ],
            &[],
        );
        let scan = handles
            .session_scan
            .borrow_mut()
            .take()
            .expect("preview scan parked");
        let selected = scan
            .select
            .borrow()
            .selected()
            .map(|item| item.filter_key)
            .expect("current selected");
        assert_eq!(
            scan.ids
                .borrow()
                .get(&selected)
                .map(|target| target.session.as_str()),
            Some("current")
        );
        assert!(scan.is_open(&handles.stack.borrow()));
        extend_session_scan(
            &scan,
            &[preview(
                "current",
                Some("current prompt"),
                2,
                Duration::minutes(2),
            )],
            Utc::now(),
        );
        let selected = scan
            .select
            .borrow()
            .selected()
            .map(|item| item.filter_key)
            .expect("current still selected");
        assert_eq!(
            scan.ids
                .borrow()
                .get(&selected)
                .map(|target| target.session.as_str()),
            Some("current")
        );
        assert!(selected.contains("current prompt"));
        assert_eq!(
            scan.select.borrow().visible_labels().len(),
            2,
            "unread rows remain usable"
        );
        scan.finish(true);
        let drawn = drawn_rows(&handles).join("\n");
        assert!(drawn.contains("preview search incomplete"), "{drawn}");
        scan.finish(false);
        assert_eq!(
            scan.window.as_ref().unwrap().borrow().title,
            "Switch thread"
        );
        if let Some(cancel) = scan.select.borrow_mut().on_cancel.as_mut() {
            cancel(&mut EventContext::new());
        }
        assert!(!scan.is_open(&handles.stack.borrow()));
        assert!(handles.session_request.borrow().is_none());
    }

    /// Previews land one at a time behind an already usable list. Each arrival
    /// fills in its own row and leaves the highlight on the row the user put it
    /// on, including when that row is the one being filled in.
    #[test]
    fn arriving_previews_fill_rows_in_place_and_keep_the_highlight() {
        let handles = OverlayHandles::for_tests();
        let rows: Vec<_> = (0..40)
            .map(|i| directory_row(&format!("s{i:02}"), None, None, Duration::minutes(i)))
            .collect();
        open_snapshot(&handles, "s00".to_string(), None, &rows, &[]);
        let scan = handles
            .session_scan
            .borrow_mut()
            .take()
            .expect("preview scan parked");
        drawn_rows(&handles);
        assert!(
            scan.select
                .borrow()
                .select_matching(|item| item.filter_key.contains("s33"))
        );
        let before = drawn_rows(&handles);
        let anchor = before
            .iter()
            .position(|row| row.contains("s32"))
            .expect("an unchanged row is visible beside the selection");
        for i in [33i64, 5, 31] {
            extend_session_scan(
                &scan,
                &[preview(
                    &format!("s{i:02}"),
                    Some(&format!("prompt {i}")),
                    1,
                    Duration::minutes(i),
                )],
                Utc::now(),
            );
            let selected = scan
                .select
                .borrow()
                .selected()
                .map(|item| item.filter_key)
                .expect("highlight present");
            assert_eq!(
                scan.ids
                    .borrow()
                    .get(&selected)
                    .map(|target| target.session.as_str()),
                Some("s33"),
                "arrival of s{i:02} moved the highlight"
            );
            assert_eq!(
                drawn_rows(&handles)
                    .iter()
                    .position(|row| row.contains("s32")),
                Some(anchor),
                "arrival of s{i:02} scrolled the viewport"
            );
        }
        assert!(
            scan.select
                .borrow()
                .selected()
                .map(|item| item.filter_key)
                .is_some_and(|key| key.contains("prompt 33"))
        );
        let labels = scan.select.borrow().visible_labels();
        assert_eq!(labels.len(), 40);
        assert_eq!(labels[5], "prompt 5");
        assert_eq!(labels[31], "prompt 31");
        assert_eq!(labels[32], "s32", "unread rows keep their fallback label");
    }

    #[test]
    fn archive_toggle_retains_previews_and_directory_authority_across_batches() {
        use vaxis::key::{Key, Modifiers};

        let handles = OverlayHandles::for_tests();
        let rows = [
            directory_row("current", Some("directory-tag"), None, Duration::minutes(1)),
            SessionSummary {
                archived: true,
                ..directory_row("hidden", None, None, Duration::hours(1))
            },
            SessionSummary {
                archived: true,
                ..directory_row("pending", None, None, Duration::hours(2))
            },
        ];
        open_snapshot(&handles, "current".to_string(), None, &rows, &[]);
        let scan = handles.session_scan.borrow_mut().take().expect("scan");
        let widget = Rc::clone(&scan.window.as_ref().unwrap().borrow().child);
        let toggle = || {
            let key = Key {
                codepoint: u32::from('t'),
                mods: Modifiers::CTRL,
                ..Key::default()
            };
            assert!(action_matches(&key, ACTION_THREAD_TOGGLE_ARCHIVED));
            widget
                .borrow_mut()
                .capture_event(&mut EventContext::new(), &Event::KeyPress(key));
        };
        extend_session_scan(
            &scan,
            &[
                put_away(tagged(
                    preview("current", Some("current prompt"), 1, Duration::minutes(1)),
                    "stale-tag",
                )),
                preview("hidden", Some("hidden prompt"), 2, Duration::hours(1)),
                preview(
                    "outside-snapshot",
                    Some("must not appear"),
                    1,
                    Duration::zero(),
                ),
            ],
            Utc::now(),
        );
        assert_eq!(scan.select.borrow().visible_labels(), ["current prompt"]);
        let current = scan.select.borrow().selected().expect("current selected");
        assert_eq!(current.scope_key.as_deref(), Some("directory-tag"));
        assert!(!current.strikethrough);
        assert!(!current.filter_key.contains("stale-tag"));

        toggle();
        assert_eq!(
            scan.select.borrow().visible_labels(),
            ["current prompt", "hidden prompt", "pending"]
        );
        extend_session_scan(
            &scan,
            &[preview(
                "pending",
                Some("pending prompt"),
                3,
                Duration::hours(2),
            )],
            Utc::now(),
        );
        assert_eq!(
            scan.select.borrow().visible_labels(),
            ["current prompt", "hidden prompt", "pending prompt"]
        );
        toggle();
        extend_session_scan(
            &scan,
            &[preview(
                "hidden",
                Some("enriched hidden prompt"),
                4,
                Duration::hours(1),
            )],
            Utc::now(),
        );
        assert_eq!(scan.select.borrow().visible_labels(), ["current prompt"]);
        toggle();
        assert_eq!(
            scan.select.borrow().visible_labels(),
            ["current prompt", "enriched hidden prompt", "pending prompt"]
        );
        assert_eq!(
            scan.select.borrow().selected().unwrap().filter_key,
            current.filter_key
        );
        assert!(
            scan.select
                .borrow()
                .select_matching(|item| item.label == "enriched hidden prompt")
        );
        let picked = scan.select.borrow().selected().unwrap();
        assert!(
            picked.strikethrough,
            "archive state comes from the directory"
        );
        if let Some(confirm) = scan.select.borrow_mut().on_confirm.as_mut() {
            confirm(&mut EventContext::new(), &picked);
        }
        assert!(
            matches!(handles.session_request.borrow().as_ref(), Some(SessionRequest::Resume(id)) if id == "hidden")
        );
    }

    /// A tag can be 80 bytes, so the column truncates. The filter still sees
    /// the whole label, so a query for the part that was cut off finds the row.
    #[test]
    fn a_long_tag_truncates_in_its_column_but_not_in_the_filter() {
        let long = "release-candidate-verification";
        let p = tagged(
            preview("2025-05-09", Some("prompt"), 1, Duration::hours(1)),
            long,
        );
        let item = preview_item(&p, false, Utc::now());
        let column = item.prefix.expect("a tagged row has the column");
        assert_eq!(column.chars().count(), TAG_COLUMN_MAX_CHARS);
        assert!(column.ends_with('\u{2026}'), "{column}");
        assert_eq!(item.scope_key.as_deref(), Some(long));
        assert!(item.filter_key.contains(long));
    }

    #[test]
    fn confirming_a_different_row_parks_resume() {
        let previews = vec![
            preview("2025-05-10", Some("newest"), 1, Duration::minutes(1)),
            preview("2025-05-09", Some("older"), 1, Duration::hours(1)),
        ];
        let (scan, handles) = scan_over(previews, "2025-05-09");
        // The current row (older) is pre-selected; move down onto the
        // first row and confirm it.
        scan.select
            .borrow()
            .select_matching(|item| item.filter_key.contains("2025-05-10"));
        let picked = scan.select.borrow().selected().expect("a row is selected");
        // Fire the confirm callback directly with the picked item.
        if let Some(cb) = scan.select.borrow_mut().on_confirm.as_mut() {
            let mut ctx = vaxis::vxfw::EventContext::new();
            cb(&mut ctx, &picked);
        }
        assert!(
            matches!(handles.session_request.borrow().as_ref(), Some(SessionRequest::Resume(id)) if id == "2025-05-10"),
            "parked a resume for the picked id: {:?}",
            handles.session_request.borrow().as_ref().map(|_| ()),
        );
    }

    #[test]
    fn confirming_the_current_row_parks_resume_and_closes() {
        let previews = vec![preview("2025-05-09", Some("only"), 1, Duration::hours(1))];
        let (scan, handles) = scan_over(previews, "2025-05-09");
        let picked = scan.select.borrow().selected().expect("a row is selected");
        if let Some(cb) = scan.select.borrow_mut().on_confirm.as_mut() {
            let mut ctx = vaxis::vxfw::EventContext::new();
            cb(&mut ctx, &picked);
        }
        assert!(
            matches!(handles.session_request.borrow().as_ref(), Some(SessionRequest::Resume(id)) if id == "2025-05-09"),
            "the frontend decides whether the current row is a no-op or retry",
        );
        assert!(
            !handles.stack.borrow().is_open(),
            "confirm closes the overlay"
        );
    }

    /// Drive the REAL confirm closure `open_session_selector` builds, over a
    /// live overlay stack, having filled the list and selected a non-current
    /// row. Returns the parked request, the stack (to check open/closed), and
    /// the toast stack.
    #[expect(clippy::type_complexity)]
    fn confirm_switch_over() -> (
        Rc<RefCell<Option<SessionRequest>>>,
        Rc<RefCell<crate::overlay::OverlayStack>>,
        crate::toasts::ToastStack,
    ) {
        let handles = OverlayHandles::for_tests();

        open_snapshot(
            &handles,
            "current".to_string(),
            None,
            &[directory_row("other", None, None, Duration::hours(1))],
            &[],
        );
        let scan = handles
            .session_scan
            .borrow_mut()
            .take()
            .expect("open parked a scan");
        let previews = vec![preview(
            "other",
            Some("other prompt"),
            1,
            Duration::hours(1),
        )];
        extend_session_scan(&scan, &previews, Utc::now());
        scan.select
            .borrow()
            .select_matching(|item| item.filter_key.contains("other"));
        let picked = scan.select.borrow().selected().expect("a row is selected");
        if let Some(cb) = scan.select.borrow_mut().on_confirm.as_mut() {
            let mut ctx = vaxis::vxfw::EventContext::new();
            cb(&mut ctx, &picked);
        }
        (
            Rc::clone(&handles.session_request),
            Rc::clone(&handles.stack),
            Rc::clone(&handles.toasts),
        )
    }

    /// Selection depends on the row, not runtime work state.
    #[test]
    fn confirm_switch_parks_and_closes() {
        let (request, stack, toasts) = confirm_switch_over();
        assert!(
            matches!(request.borrow().as_ref(), Some(SessionRequest::Resume(id)) if id == "other"),
            "an idle switch parks a resume for the picked id",
        );
        assert!(!stack.borrow().is_open(), "the confirm closed the overlay");
        assert!(
            crate::toasts::toast_texts(&toasts).is_empty(),
            "no toast raised while idle"
        );
    }

    #[test]
    fn format_age_uses_expected_buckets() {
        let now = Utc::now();
        assert_eq!(format_age(now, now - Duration::seconds(10)), "now");
        assert_eq!(format_age(now, now - Duration::minutes(3)), "3m");
        assert_eq!(format_age(now, now - Duration::hours(2)), "2h");
        assert_eq!(format_age(now, now - Duration::days(3)), "3d");
        assert_eq!(format_age(now, now - Duration::days(14)), "2w");
        assert_eq!(format_age(now, now - Duration::days(60)), "2mo");
        assert_eq!(format_age(now, now - Duration::days(800)), "2y");
    }

    #[test]
    fn inline_metadata_carries_count_created_and_last() {
        let now = chrono::NaiveDate::from_ymd_opt(2025, 5, 11)
            .unwrap()
            .and_hms_opt(20, 0, 0)
            .unwrap()
            .and_utc();
        let p = SessionPreview {
            session_id: "2025-05-11-13-22-00-000".into(),
            modified: now - Duration::hours(2),
            created_at: chrono::NaiveDate::from_ymd_opt(2025, 5, 11)
                .unwrap()
                .and_hms_opt(13, 22, 0)
                .unwrap()
                .and_utc(),
            last_message_at: now - Duration::hours(2),
            message_count: 42,
            first_user_message: Some("refactor".into()),
            tag: None,
            archived: false,
        };
        assert_eq!(
            metadata_text(&preview_item(&p, false, now)),
            "idle 42 msgs created 13:22 last 2h"
        );
        assert_eq!(
            metadata_text(&preview_item(&tagged(p, "fix-auth"), false, now)),
            "idle 42 msgs created 13:22 last 2h",
            "the label has a column of its own and does not lead this one",
        );
    }

    /// A tag from a hand-edited sidecar is folded before it reaches the
    /// column, and a row built from one draws. The store's own write path
    /// rejects a control character, but the file it writes can be edited
    /// afterwards, and a lone carriage return in a drawn row is a panic in the
    /// frame rather than a stray glyph.
    #[test]
    fn a_control_character_in_a_stored_tag_never_reaches_the_column() {
        use vaxis::vxfw::{FilterableSelect, SelectStyles, Widget};

        let p = tagged(
            preview("2025-05-09-14-30-00", Some("debug"), 42, Duration::hours(2)),
            "ab\rcd",
        );
        let item = preview_item(&p, false, Utc::now());
        assert_eq!(item.prefix.as_deref(), Some("abcd"));
        assert_eq!(item.scope_key.as_deref(), Some("abcd"));
        assert!(!item.filter_key.contains('\r'), "{}", item.filter_key);

        let mut select = FilterableSelect::new(vec![item], SelectStyles::default());
        let surface = select.draw(&crate::test_support::draw_ctx(60, Some(10)));
        assert!(!surface.children.is_empty(), "the row drew");
    }

    #[test]
    fn current_marker_uses_the_sidebar_accent_in_each_theme() {
        use crate::transcript::vaxis_color;
        use aj_app::theme::{ColorMode, Theme, ThemeColor};

        for theme in [
            Theme::bundled_dark_with_mode(ColorMode::Truecolor),
            Theme::bundled_light_with_mode(ColorMode::Truecolor),
        ] {
            let accent = vaxis_color(theme.fg_color(ThemeColor::Accent), theme.color_mode());
            let muted = vaxis_color(theme.fg_color(ThemeColor::Muted), theme.color_mode());
            assert_ne!(
                accent, muted,
                "the fixture distinguishes marker and tag colors"
            );
            let mut handles = OverlayHandles::for_tests();
            handles.chrome = crate::overlay::OverlayChrome::from_theme(&theme);
            open_snapshot(
                &handles,
                "current".to_string(),
                None,
                &[directory_row("current", None, None, Duration::hours(1))],
                &[],
            );
            let scan = handles.session_scan.borrow_mut().take().expect("scan");
            extend_session_scan(
                &scan,
                &[preview("current", Some("prompt"), 1, Duration::hours(1))],
                Utc::now(),
            );
            let window = Rc::clone(&handles.stack.borrow().top().expect("open").widget);
            let surface = window
                .borrow_mut()
                .draw(&crate::test_support::draw_ctx(100, Some(20)));
            let cells = crate::test_support::flatten(&surface);
            let marker = cells
                .iter()
                .flatten()
                .find(|cell| cell.char.grapheme() == FOCUS_MARKER)
                .expect("current marker drew");
            assert_eq!(marker.style.fg, accent);
        }
    }

    #[test]
    fn metadata_and_current_marker_survive_a_long_trailing_preview() {
        for host in [None, Some("long-lab")] {
            let handles = OverlayHandles::for_tests();
            let text = format!("{}search-tail", "preview-start ".repeat(30));
            let previews = vec![
                tagged(
                    preview("current", Some(&text), 42, Duration::hours(2)),
                    "alpha",
                ),
                tagged(
                    preview("other", Some("other prompt"), 1, Duration::hours(1)),
                    "b",
                ),
            ];
            let rows = [
                SessionSummary {
                    working: true,
                    ..directory_row("current", Some("alpha"), host, Duration::hours(2))
                },
                directory_row("other", Some("b"), host, Duration::hours(1)),
                directory_row("pending", None, host, Duration::minutes(1)),
            ];
            open_snapshot(&handles, "current".to_string(), None, &rows, &[]);
            let scan = handles.session_scan.borrow_mut().take().expect("scan");
            extend_session_scan(&scan, &previews, Utc::now());
            assert!(
                scan.select
                    .borrow()
                    .select_matching(|item| item.filter_key.contains("other"))
            );
            for width in [100, 120] {
                let window = Rc::clone(&handles.stack.borrow().top().expect("open").widget);
                let surface = window
                    .borrow_mut()
                    .draw(&crate::test_support::draw_ctx(width, Some(20)));
                let rows = crate::test_support::rows(&surface);
                let current = rows
                    .iter()
                    .find(|line| line.contains("alpha"))
                    .expect("current row");
                assert!(
                    current.contains('▌'),
                    "the current marker does not follow selection: {current}"
                );
                assert!(!current.contains("(current)"), "{current}");
                for metadata in ["working", "42", "msgs", "created", "last 2h"] {
                    assert!(
                        current.find(metadata).expect("metadata visible")
                            < current
                                .find("preview-start")
                                .expect("preview follows metadata"),
                        "{current}"
                    );
                }
                assert!(
                    current.contains('…') && !current.contains("search-tail"),
                    "only the preview tail clips: {current}"
                );
                let other = rows
                    .iter()
                    .find(|line| line.contains("other prompt"))
                    .expect("selected other row");
                assert!(
                    !other.contains('▌'),
                    "selection must not gain the current marker: {other}"
                );
                assert!(current.contains("42 msgs"), "{current}");
                assert!(other.contains("1 msg "), "{other}");
                assert!(!current.contains('·') && !other.contains('·'));
                let column = |line: &str, text: &str| {
                    line[..line.find(text).expect("field visible")]
                        .chars()
                        .count()
                };
                for field in ["msg", "created", "last", "preview-start"] {
                    let other_field = if field == "preview-start" {
                        "other prompt"
                    } else {
                        field
                    };
                    assert_eq!(
                        column(current, field),
                        column(other, other_field),
                        "{current}\n{other}"
                    );
                }
                assert_eq!(
                    column(current, "42") + 2,
                    column(other, "1") + 1,
                    "counts right-align"
                );
            }
        }
    }

    #[test]
    fn browser_budgets_metadata_for_prompts_on_resize_without_clipping_search() {
        use vaxis::key::Key;
        use vaxis::vxfw::{Event, EventContext, Phase};

        let long_host = format!("{}host-needle", "h".repeat(69));
        assert_eq!(long_host.len(), 80);
        let unicode_host = "界e\u{301}".repeat(13);
        for (mode, host) in [
            ("local", None),
            ("direct", None),
            ("gateway", Some("lab")),
            ("gateway", Some(long_host.as_str())),
            ("gateway", Some(unicode_host.as_str())),
        ] {
            let handles = OverlayHandles::for_tests();
            let prompt = "recognize this session and its long first line\nprompt-needle";
            let mut previews = [
                tagged(
                    preview("current", Some(prompt), 123456, Duration::hours(2)),
                    "tag",
                ),
                preview(
                    "other",
                    Some("another session prompt"),
                    1,
                    Duration::hours(1),
                ),
            ];
            previews[0].created_at = Utc::now() - Duration::days(800);
            let host_id = host.map(|_| "host-a");
            let hosts = if mode == "local" {
                Vec::new()
            } else {
                vec![DirectoryHost {
                    id: host_id.map(str::to_string),
                    address: Some("https://direct.example".to_string()),
                    name: Some(
                        host.unwrap_or("direct host must not be a column")
                            .to_string(),
                    ),
                    working_directory: None,
                    unreachable: false,
                }]
            };
            let rows = [
                SessionSummary {
                    unreachable: true,
                    ..directory_row("current", Some("tag"), host_id, Duration::hours(2))
                },
                directory_row("other", None, host.map(|_| "host-b"), Duration::hours(1)),
            ];
            open_snapshot(&handles, "current".to_string(), None, &rows, &hosts);
            let scan = handles.session_scan.borrow_mut().take().expect("scan");
            extend_session_scan(&scan, &previews, Utc::now());
            let window = Rc::clone(&handles.stack.borrow().top().expect("open").widget);
            let draw = |width| {
                let (_, size) =
                    OverlayPlacement::Large.resolve(vaxis::vxfw::Size { width, height: 24 });
                let surface = window.borrow_mut().draw(&crate::test_support::draw_ctx(
                    size.width,
                    Some(size.height),
                ));
                crate::test_support::flatten(&surface)
            };
            let mut wide = None;
            for width in [160, 100, 80, 64, 48, 160] {
                let cells = draw(width);
                let row = cells
                    .iter()
                    .find(|row| row.iter().any(|cell| cell.char.grapheme() == "▌"))
                    .expect("the current row draws");
                let text: String = row.iter().map(|cell| cell.char.grapheme()).collect();
                assert!(
                    text.contains("recognize this"),
                    "mode={mode}, host={host:?}, width={width}: {text}"
                );
                assert!(
                    !text.contains("direct host"),
                    "direct connections need no host column: {text}"
                );
                let metadata = &text[..text.find("recognize").unwrap()];
                // At very narrow widths even a short tag shares the clipping
                // budget. Metadata still precedes a recognizable prompt.
                if width == 48 {
                    assert!(
                        metadata
                            .split('▌')
                            .nth(1)
                            .unwrap()
                            .trim_start()
                            .starts_with('t'),
                        "tag remains identifiable: {text}"
                    );
                } else {
                    assert!(metadata.contains("tag"), "{text}");
                }
                assert!(
                    !text.contains("prompt-needle"),
                    "search tail is not rendered"
                );
                // The host needs four cells to show both graphemes and an
                // ellipsis. Narrower layouts may clip it to the wide glyph.
                if host.is_some_and(|host| host.starts_with('界')) && width >= 80 {
                    assert!(
                        row.iter()
                            .any(|cell| cell.char.grapheme() == "界" && cell.char.width == 2),
                        "{text}"
                    );
                    assert!(
                        row.iter()
                            .any(|cell| cell.char.grapheme() == "e\u{301}" && cell.char.width == 1),
                        "{text}"
                    );
                }
                if width == 160 {
                    for field in ["unreachable", "123456 msgs", "created", "last 2h"] {
                        assert!(metadata.contains(field), "{text}");
                    }
                    if let Some(wide) = &wide {
                        assert_eq!(&text, wide, "expanding restores the original layout");
                    } else {
                        wide = Some(text);
                    }
                }
            }

            // Query the clipped host suffix and the undisplayed second prompt
            // line through the actual overlay's focus, not a shortened row key.
            let queries = if host == Some(long_host.as_str()) {
                vec!["host-needle", "prompt-needle"]
            } else {
                vec!["prompt-needle"]
            };
            let focus = Rc::clone(&handles.stack.borrow().top().expect("open").focus);
            for query in queries {
                let query_len = scan.select.borrow().query().chars().count();
                for _ in 0..query_len {
                    let mut ctx = EventContext::new();
                    ctx.phase = Phase::AtTarget;
                    focus.borrow_mut().handle_event(
                        &mut ctx,
                        &Event::KeyPress(Key {
                            codepoint: Key::BACKSPACE,
                            ..Key::default()
                        }),
                    );
                }
                for c in query.chars() {
                    let mut ctx = EventContext::new();
                    ctx.phase = Phase::AtTarget;
                    focus.borrow_mut().handle_event(
                        &mut ctx,
                        &Event::KeyPress(Key {
                            codepoint: u32::from(c),
                            text: Some(c.to_string().into()),
                            ..Key::default()
                        }),
                    );
                }
                assert_eq!(scan.select.borrow().visible_labels().len(), 1);
                let text: String = draw(64)
                    .iter()
                    .flatten()
                    .map(|cell| cell.char.grapheme())
                    .collect();
                assert!(text.contains("recognize this"), "{text}");
                assert!(!text.contains("another session"), "{text}");
            }
        }
    }

    /// The composed overlay's drawn rows: the window the stack holds, drawn
    /// and composited the way a frame paints it.
    fn drawn_rows(handles: &OverlayHandles) -> Vec<String> {
        let stack = handles.stack.borrow();
        let window = &stack.top().expect("the selector is open").widget;
        let surface = window
            .borrow_mut()
            .draw(&crate::test_support::draw_ctx(90, Some(20)));
        crate::test_support::rows(&surface)
    }

    /// Three rows the filter can tell apart: two labelled, one not, with
    /// `fix` reachable through a prompt as well as through a label.
    fn filter_previews() -> Vec<SessionPreview> {
        vec![
            tagged(
                preview(
                    "2025-05-10-00-00-00",
                    Some("refactor the parser"),
                    3,
                    Duration::minutes(1),
                ),
                "fix-auth",
            ),
            preview(
                "2025-05-09-00-00-00",
                Some("fix the streaming bug"),
                2,
                Duration::hours(1),
            ),
            tagged(
                preview(
                    "2025-05-08-00-00-00",
                    Some("write the docs"),
                    1,
                    Duration::hours(4),
                ),
                "eval-run",
            ),
        ]
    }

    /// Open the real selector over `previews` and type `query` into it one
    /// key at a time, through the widget the overlay stack hands focus to.
    /// Nothing here reaches past the composed overlay, so dropping the scope
    /// wiring or the tag column shows up in the drawn rows.
    fn selector_over(previews: &[SessionPreview], query: &str) -> (OverlayHandles, SessionScan) {
        use vaxis::key::Key;
        use vaxis::vxfw::{Event, EventContext, Phase};

        let handles = OverlayHandles::for_tests();
        open_snapshot(
            &handles,
            "current".to_string(),
            None,
            &snapshot(previews),
            &[],
        );
        let scan = handles
            .session_scan
            .borrow_mut()
            .take()
            .expect("open parked a scan");
        extend_session_scan(&scan, previews, Utc::now());

        let focus = Rc::clone(&handles.stack.borrow().top().expect("open").focus);
        for c in query.chars() {
            let event = Event::KeyPress(Key {
                codepoint: u32::from(c),
                text: Some(c.to_string().into()),
                ..Key::default()
            });
            let mut ctx = EventContext::new();
            ctx.phase = Phase::AtTarget;
            focus.borrow_mut().handle_event(&mut ctx, &event);
        }
        (handles, scan)
    }

    /// The labels of the rows a query left visible, in rank order.
    fn matched(previews: &[SessionPreview], query: &str) -> Vec<String> {
        let (_handles, scan) = selector_over(previews, query);
        // Bound to a name so the `Ref` is released before `scan` drops.
        let labels = scan.select.borrow().visible_labels();
        labels
    }

    #[test]
    fn preview_updates_refilter_the_full_prompt_and_keep_the_selected_identity() {
        let (handles, scan) = selector_over(
            &[
                preview("first", Some("not a match"), 1, Duration::minutes(1)),
                preview("second", Some("needle selected"), 1, Duration::hours(1)),
            ],
            "needle",
        );
        assert_eq!(scan.select.borrow().visible_labels(), ["needle selected"]);
        extend_session_scan(
            &scan,
            &[
                preview("first", Some("needle"), 2, Duration::minutes(1)),
                preview(
                    "second",
                    Some("recognizable prompt\nneedle"),
                    2,
                    Duration::hours(1),
                ),
            ],
            Utc::now(),
        );
        assert_eq!(scan.select.borrow().query(), "needle");
        let labels = scan.select.borrow().visible_labels();
        assert_eq!(labels.len(), 2);
        assert!(labels.iter().any(|label| label == "recognizable prompt"));
        let picked = scan
            .select
            .borrow()
            .selected()
            .expect("selection survives enrichment");
        assert_eq!(
            scan.ids
                .borrow()
                .get(&picked.filter_key)
                .map(|target| target.session.as_str()),
            Some("second")
        );
        if let Some(confirm) = scan.select.borrow_mut().on_confirm.as_mut() {
            confirm(&mut EventContext::new(), &picked);
        }
        assert!(
            matches!(handles.session_request.borrow().as_ref(), Some(SessionRequest::Resume(id)) if id == "second")
        );
    }

    /// The tag joins the corpus the plain query already searched, so an id, a
    /// prompt and a label all find their row with no syntax to learn.
    #[test]
    fn a_plain_query_matches_ids_previews_and_tags_alike() {
        let previews = filter_previews();
        assert_eq!(matched(&previews, "refactor"), ["refactor the parser"]);
        assert_eq!(matched(&previews, "2025-05-08"), ["write the docs"]);
        assert_eq!(matched(&previews, "eval-run"), ["write the docs"]);
        assert_eq!(
            matched(&previews, "fix"),
            ["refactor the parser", "fix the streaming bug"],
            "unscoped, a label and a prompt are equally good matches",
        );
    }

    #[test]
    fn prose_search_requires_literal_terms_and_supports_quoted_phrases() {
        let previews = vec![
            preview(
                "scattered",
                Some("pondering something I was: here's"),
                1,
                Duration::minutes(1),
            ),
            preview(
                "gapped",
                Some("here's something I was p-o-n-d-e-r-i-n-g"),
                1,
                Duration::minutes(2),
            ),
            preview(
                "phrase",
                Some("Here's something I was pondering"),
                1,
                Duration::minutes(3),
            ),
        ];
        assert_eq!(
            matched(&previews, "here's something I was pondering"),
            [
                "Here's something I was pondering",
                "pondering something I was: here's"
            ],
        );
        for query in [
            "\"here's something I was pondering",
            "\"here's something I was pondering\"",
        ] {
            assert_eq!(
                matched(&previews, query),
                ["Here's something I was pondering"]
            );
        }
    }

    /// The `#` prefix narrows to the labels: the row whose only `fix` is in
    /// its prompt drops out, and so does every unlabelled row.
    #[test]
    fn a_hash_prefixed_query_matches_tags_only() {
        let previews = filter_previews();
        assert_eq!(matched(&previews, "#fix"), ["refactor the parser"]);
        assert_eq!(
            matched(&previews, "#refactor"),
            Vec::<String>::new(),
            "the prompt is out of scope under the sigil",
        );
    }

    /// A bare `#` is the empty scoped query, so it lists the labelled
    /// sessions and nothing else.
    #[test]
    fn a_bare_hash_lists_the_labelled_sessions() {
        assert_eq!(
            matched(&filter_previews(), "#"),
            ["refactor the parser", "write the docs"],
        );
    }

    /// A project where nothing is labelled has nothing in scope, so a `#`
    /// query comes up empty instead of falling back to the corpus.
    #[test]
    fn a_hash_query_over_an_unlabelled_project_matches_nothing() {
        let previews = vec![
            preview(
                "2025-05-10-00-00-00",
                Some("refactor"),
                1,
                Duration::hours(1),
            ),
            preview("2025-05-09-00-00-00", Some("debug"), 1, Duration::hours(2)),
        ];
        assert_eq!(matched(&previews, "#"), Vec::<String>::new());
        assert_eq!(matched(&previews, "#refactor"), Vec::<String>::new());
    }

    /// Only the leading `#` is a sigil. Anywhere else it is a character like
    /// any other, matched against the corpus, so a prompt that quotes an
    /// issue number is still findable.
    #[test]
    fn a_hash_inside_a_query_is_literal() {
        let previews = vec![
            preview(
                "2025-05-10-00-00-00",
                Some("close issue #42"),
                1,
                Duration::hours(1),
            ),
            tagged(
                preview(
                    "2025-05-09-00-00-00",
                    Some("unrelated"),
                    1,
                    Duration::hours(2),
                ),
                "issue-42",
            ),
        ];
        assert_eq!(matched(&previews, "issue #4"), ["close issue #42"]);
    }

    /// The tag column is drawn, and drawn beside the preview rather than in
    /// place of it. This goes through `open_session_selector` and the window
    /// it pushes, so the column surviving in `build_item` alone is not enough
    /// to pass.
    #[test]
    fn the_tag_column_draws_beside_the_preview() {
        let (handles, _scan) = selector_over(&filter_previews(), "");
        let rows = drawn_rows(&handles);
        let row = rows
            .iter()
            .find(|row| row.contains("refactor the parser"))
            .expect("the labelled row drew");
        let tag_at = row.find("fix-auth").expect("the tag column drew");
        let preview_at = row.find("refactor the parser").expect("checked above");
        assert!(tag_at < preview_at, "tag column left of the preview: {row}");
        assert!(
            row.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains("3 msgs created "),
            "and the metadata column is still there: {row}",
        );

        // The unlabelled row keeps its preview, indented into the same column.
        let plain = rows
            .iter()
            .find(|row| row.contains("fix the streaming bug"))
            .expect("the unlabelled row drew");
        assert_eq!(
            plain.find("fix the streaming bug"),
            Some(preview_at),
            "every row's preview starts in the same column: {plain}",
        );
    }

    /// An archived session for the selector's fixtures.
    fn put_away(preview: SessionPreview) -> SessionPreview {
        SessionPreview {
            archived: true,
            ..preview
        }
    }

    /// The rows for `previews`, as the overlay builds them.
    fn rows_for(previews: &[SessionPreview], current: &str, reveal: bool) -> Vec<String> {
        let ids = Rc::new(RefCell::new(HashMap::new()));
        build_items(
            &ids,
            &snapshot_rows(&snapshot(previews), &[], previews),
            (current, None),
            reveal,
            Utc::now(),
        )
        .into_iter()
        .map(|item| item.label)
        .collect()
    }

    /// Archived sessions are out of the list until the toggle asks for them,
    /// and a revealed one comes back where its date puts it rather than into a
    /// group of its own.
    #[test]
    fn archived_previews_leave_the_list_until_the_toggle_asks() {
        let previews = vec![
            preview("2025-05-10", Some("still working"), 1, Duration::minutes(1)),
            put_away(preview(
                "2025-05-09",
                Some("done with"),
                1,
                Duration::hours(1),
            )),
            preview("2025-05-08", Some("also working"), 1, Duration::hours(2)),
        ];
        assert_eq!(
            rows_for(&previews, "none", false),
            vec!["still working", "also working"],
            "an archived session is listed before anything asked for it",
        );
        assert_eq!(
            rows_for(&previews, "none", true),
            vec!["still working", "done with", "also working"],
            "the reveal dropped a row, or moved one out of its place",
        );
    }

    /// The session the user is in is listed whatever its bit says, which is
    /// the sidebar's exemption for the row it draws as focused: archiving the
    /// session you are working in leaves it in front of you.
    #[test]
    fn the_current_session_is_listed_though_archived() {
        let previews = vec![
            put_away(preview(
                "current",
                Some("what I am in"),
                1,
                Duration::minutes(1),
            )),
            put_away(preview(
                "2025-05-09",
                Some("done with"),
                1,
                Duration::hours(1),
            )),
        ];
        assert_eq!(
            rows_for(&previews, "current", false),
            vec!["what I am in"],
            "the session on screen dropped out from under the user",
        );
    }

    #[test]
    fn archived_rows_strike_all_text_without_changing_layout_or_colors() {
        let now = Utc::now();
        let text = format!("saved prompt {}", "x".repeat(200));
        let base = tagged(
            preview("session", Some(&text), 42, Duration::hours(1)),
            "kept",
        );
        for host in [None, Some("lab")] {
            let draw = |archived: bool| {
                let handles = OverlayHandles::for_tests();
                let mut preview = base.clone();
                let mut row = directory_row("session", Some("kept"), host, Duration::hours(1));
                row.archived = archived;
                // Preview reads may race archive changes. The directory's
                // bit remains authoritative for every browser.
                preview.archived = !archived;
                open_snapshot(&handles, "session".to_string(), None, &[row], &[]);
                let scan = handles.session_scan.borrow_mut().take().expect("scan");
                extend_session_scan(&scan, &[preview], now);
                let window = Rc::clone(&handles.stack.borrow().top().expect("open").widget);
                let surface = window
                    .borrow_mut()
                    .draw(&crate::test_support::draw_ctx(100, Some(20)));
                crate::test_support::flatten(&surface)
                    .into_iter()
                    .find(|row| {
                        row.iter()
                            .map(|cell| cell.char.grapheme())
                            .collect::<String>()
                            .contains("saved prompt")
                    })
                    .expect("session row drew")
            };
            let plain = draw(false);
            let archived = draw(true);
            assert_eq!(plain.len(), archived.len());
            let text: String = archived.iter().map(|cell| cell.char.grapheme()).collect();
            assert!(
                text.contains('▌') && text.contains('…'),
                "marker and clipped preview are exercised: {text}"
            );
            assert!(!text.contains("archived"), "no archive column: {text}");
            for (plain, archived) in plain.iter().zip(&archived) {
                assert_eq!(
                    plain.char, archived.char,
                    "archive state cannot move columns"
                );
                assert_eq!(plain.style.fg, archived.style.fg);
                assert_eq!(plain.style.bg, archived.style.bg);
                let glyph = archived.char.grapheme();
                if !glyph.trim().is_empty() && glyph != "│" {
                    assert!(!plain.style.strikethrough, "normal row: {glyph}");
                    assert!(archived.style.strikethrough, "archived row: {glyph}");
                }
            }
        }
    }

    /// The footer says the chord and what it offers, so the toggle is
    /// discoverable from the overlay rather than from the keybinding list.
    #[test]
    fn the_footer_offers_the_archived_toggle_both_ways() {
        let hidden = subtitle(false);
        let shown = subtitle(true);
        let chord = action_shortcut(ACTION_THREAD_TOGGLE_ARCHIVED).expect("a default chord");
        assert!(hidden.contains(&chord), "{hidden}");
        assert!(
            hidden.contains("show archived"),
            "the footer offers no way to see archived sessions: {hidden}",
        );
        assert!(
            shown.contains("hide archived"),
            "the footer still offers to show what it is showing: {shown}",
        );
    }

    /// The confirm/close subtitle resolves its key labels from the
    /// keybinding data, so a rebind moves both the rendered hint and the
    /// assertion together rather than tracking a literal.
    #[test]
    fn subtitle_resolves_confirm_and_close_labels() {
        let s = subtitle(false);
        assert!(s.contains(&confirm_key_label()), "{s}");
        assert!(s.contains(&close_key_label()), "{s}");
    }
}
