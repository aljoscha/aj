//! The transcript view: a scrolling `ListView` over the active
//! transcript's entries.
//!
//! One list item per [`Entry`], built on demand from the shared
//! [`ChatState`] via `Source::Builder`, so a long transcript only
//! materializes the visible rows each frame. The per-entry widget
//! builder ([`build_entry_widget`]) is shared with the sub-agent
//! box, which lays the same widgets out inside its own frame.

mod focused;

use focused::{FocusedTranscript, GroupId};

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::{Rc, Weak};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use aj_agent::events::AgentId;
use aj_agent::message::TaskOutcome;
use aj_agent::tool::{BashStreamTruncation, TaskStatus, ToolDetails, TruncationCause};
use aj_app::chat::{
    AssistantEntry, ChatState, CompactionEntry, Entry, EntryId, EntryKind, NoticeLevel,
    SubAgentEntry, SubAgentStatus, TaskNotificationEntry, ToolEntry, ToolStatus, UserEntry,
};
use aj_app::footer::format_tokens;
use aj_app::keybindings::{
    ACTION_COPY_MESSAGE, ACTION_FORK_MESSAGE, ACTION_THINKING_TOGGLE, action_shortcut,
    format_keybinding,
};
use aj_app::markdown::{Emphasis, RenderOpts};
use aj_app::theme::{ColorMode, Theme, ThemeBg, ThemeColor, ThemeRgb, rgb_to_256};
use aj_models::types::AssistantContent;
use aj_tools::sanitize_terminal_output;
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;
use vaxis::cell::{Cell, Character, Color, Style};
use vaxis::gwidth;
use vaxis::key::{Key, Modifiers};
use vaxis::mouse;
use vaxis::vxfw::{
    Builder, DrawContext, Event, EventContext, ListView, MaxSize, PadValues, Padding,
    RelativePoint, RichText, ScrollBars, Size, Source, SubSurface, Surface, TextSpan, Widget,
    WidgetRef,
};

use crate::bubble::{Bubble, BubbleBorder, PADDING_X};
use crate::image_store::{ImageRender, ImageStore};
use crate::markdown_view::{MarkdownSegment, MarkdownStyles, MarkdownView};
use crate::subagent_box::{SubAgentBox, build_subagent_box, surface_rows};
use crate::terminal::TerminalCaps;
use crate::tool_cell::{
    EXPAND_KEY_LABEL, HintKind, build_tool_cell, expand_hint, strikethrough_spans,
};

/// Pre-resolved vaxis styles for the transcript's row kinds. The
/// status chrome (loader, footer, pending box) shares the same
/// palette, so its widgets hold a clone too.
///
/// Resolved once from the theme at construction. `Rgb` values are
/// downsampled to the 256-color palette when the theme's
/// [`ColorMode`] is `Color256` (vaxis emits RGB SGR unconditionally
/// and never downsamples, so the frontend does it here). A theme swap
/// rebuilds the whole struct, see [`TranscriptView::set_styles`] and
/// the shell's re-style path.
pub(crate) struct TranscriptStyles {
    pub(crate) text: Style,
    pub(crate) user: Style,
    pub(crate) thinking: Style,
    pub(crate) dim: Style,
    /// Gray tint for the chat scrollbar thumb. Concrete app scrollbar chrome, so
    /// it stays a concrete gray rather than the faint attribute `dim` carries.
    pub(crate) scrollbar_thumb: Style,
    pub(crate) warning: Style,
    pub(crate) error: Style,
    pub(crate) success: Style,
    /// The theme's primary accent, where `aj` uses its cyan (the
    /// loader spinner, the pending box's kind label).
    pub(crate) accent: Style,
    /// Bold tool name in a tool cell's header.
    pub(crate) bold: Style,
    /// Bold key label in the keybinding-hint palette color (`keybindingHint`),
    /// used by the splash's `{key} for commands` hint and the list-row shortcut
    /// column.
    pub(crate) keybinding_hint: Style,
    pub(crate) diff_add: Style,
    pub(crate) diff_remove: Style,
    /// Tool-bubble tints per visual status.
    pub(crate) tool_pending_bg: Color,
    pub(crate) tool_success_bg: Color,
    pub(crate) tool_error_bg: Color,
    /// The user-message bubble tint.
    pub(crate) user_message_bg: Color,
    /// Border glyph color for the focused user message's marker in
    /// transcript-focus mode, the theme's `borderAccent`.
    pub(crate) border_accent: Color,
    /// Background tint for a transcript selection's highlight, the theme's
    /// `TextSelectionBg` token: a macOS-style blue on
    /// light themes and a darker blue on dark themes, distinct from the
    /// menu-cursor band. Only the background is restyled over the composed
    /// frame, so the selected text stays readable.
    pub(crate) selection_bg: Color,
    /// Foreground mapper for markdown span roles, consumed by
    /// [`MarkdownView`]. Rebuilt from the theme here so a runtime swap
    /// re-tints markdown through the same `set_styles` path.
    pub(crate) markdown: MarkdownStyles,
    /// Whether markdown links emit OSC-8 hyperlinks, from
    /// [`TerminalCaps`](crate::terminal::TerminalCaps).
    pub(crate) hyperlinks: bool,
    /// Whether tool-result images render inline via kitty graphics, from
    /// [`TerminalCaps`](crate::terminal::TerminalCaps). False keeps the text
    /// placeholder.
    pub(crate) images: bool,
}

/// How transcripts are presented. This is frontend UI state, global across
/// sessions: the shell owns one value and shares it into every session's
/// [`TranscriptView`], which reads it at draw time, so a toggle reaches parked
/// sessions as well as the focused one. The chat model records everything
/// these flags hide, they only gate what is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptDisplay {
    pub(crate) show_thinking_block: bool,
    pub(crate) show_token_usage: bool,
    pub(crate) transcript_mode: aj_conf::TranscriptMode,
    /// Runtime-only, not a config setting, so it starts collapsed.
    pub(crate) tools_expanded: bool,
    pub(crate) show_image_in_terminal: bool,
    pub(crate) syntax_highlight: bool,
}

impl TranscriptDisplay {
    pub(crate) fn from_config(config: &aj_conf::Config) -> TranscriptDisplay {
        TranscriptDisplay {
            show_thinking_block: config.show_thinking_block,
            show_token_usage: config.show_token_usage,
            transcript_mode: config.transcript_mode,
            tools_expanded: false,
            show_image_in_terminal: config.show_image_in_terminal,
            syntax_highlight: config.syntax_highlighting,
        }
    }
}

impl Default for TranscriptDisplay {
    fn default() -> TranscriptDisplay {
        TranscriptDisplay::from_config(&aj_conf::Config::default())
    }
}

/// The SGR-2 faint attribute over the default foreground, used by every dim
/// transcript row, tool-cell detail, and background-task line. It is an
/// attribute, not a palette gray, so it tracks the terminal's own foreground.
pub(crate) fn faint() -> Style {
    Style {
        dim: true,
        ..Style::default()
    }
}

impl TranscriptStyles {
    pub(crate) fn from_theme(theme: &Theme, caps: TerminalCaps) -> TranscriptStyles {
        let mode = theme.color_mode();
        let fg = |token: ThemeColor| Style {
            fg: vaxis_color(theme.fg_color(token), mode),
            ..Style::default()
        };
        let bg = |token: ThemeBg| vaxis_color(theme.bg_color(token), mode);
        TranscriptStyles {
            text: fg(ThemeColor::Text),
            user: fg(ThemeColor::UserMessageText),
            thinking: Style {
                italic: true,
                ..fg(ThemeColor::ThinkingText)
            },
            dim: faint(),
            scrollbar_thumb: fg(ThemeColor::Muted),
            warning: fg(ThemeColor::Warning),
            error: fg(ThemeColor::Error),
            success: fg(ThemeColor::Success),
            accent: fg(ThemeColor::Accent),
            bold: Style {
                bold: true,
                ..fg(ThemeColor::ToolTitle)
            },
            keybinding_hint: Style {
                bold: true,
                ..fg(ThemeColor::KeybindingHint)
            },
            diff_add: fg(ThemeColor::ToolDiffAdded),
            diff_remove: fg(ThemeColor::ToolDiffRemoved),
            tool_pending_bg: bg(ThemeBg::ToolPendingBg),
            tool_success_bg: bg(ThemeBg::ToolSuccessBg),
            tool_error_bg: bg(ThemeBg::ToolErrorBg),
            user_message_bg: bg(ThemeBg::UserMessageBg),
            border_accent: vaxis_color(theme.fg_color(ThemeColor::BorderAccent), mode),
            selection_bg: bg(ThemeBg::TextSelectionBg),
            markdown: MarkdownStyles::from_theme(theme),
            hyperlinks: caps.hyperlinks,
            images: caps.images,
        }
    }
}

/// Map a theme palette value onto a vaxis color, downsampling to the
/// 256-color palette when `mode` is `Color256`.
///
/// vaxis writes an `Rgb` color as a truecolor SGR sequence with no
/// downsampling of its own, so a limited terminal would see garbled
/// colors. We fold the same `rgb_to_256` mapping the `aj` frontend
/// uses into a palette index here, so both frontends render a
/// `Color256` theme identically.
pub(crate) fn vaxis_color(rgb: ThemeRgb, mode: ColorMode) -> Color {
    match rgb {
        ThemeRgb::Rgb(r, g, b) => match mode {
            ColorMode::Truecolor => Color::Rgb([r, g, b]),
            ColorMode::Color256 => Color::Index(rgb_to_256(r, g, b)),
        },
        ThemeRgb::Ansi256(i) => Color::Index(i),
        ThemeRgb::Default => Color::Default,
    }
}

/// Source-line count shown for a collapsed task notification while
/// folded. A short preview keeps a long notification from flooding the
/// scrollback while still surfacing its first (and most informative)
/// line.
const NOTIFICATION_COLLAPSED_LINES: usize = 10;

/// Upper bound on cached slots. The live working set is the viewport (a
/// screen's worth of entries), so this sits comfortably above it. Overflow
/// evicts the least-recently-used slot, which is correctness-neutral: a
/// dropped slot simply rebuilds on its next draw. Bounding the map keeps a
/// long append-only session from growing it without limit.
const ENTRY_CACHE_CAPACITY: usize = 512;

/// One cached per-entry render: the drawn surface plus the
/// `(fingerprint, width)` it was drawn for. A lookup hits only when both
/// match the live entry, so a slot never serves stale content.
struct CachedEntry {
    fingerprint: u64,
    width: u16,
    surface: Surface,
    /// Access tick of the last lookup that touched this slot, for LRU
    /// eviction.
    last_used: u64,
}

/// Memoizes drawn per-entry surfaces keyed by `(active view, entry id)`.
///
/// Owned by [`TranscriptView`] and shared into the [`EntryBuilder`] by
/// `Rc<RefCell<..>>`. One slot per key, so stale `(fingerprint, width)`
/// variants never accumulate. View-wide render inputs (the theme, the
/// [`TranscriptDisplay`] flags, the active view) are handled by clearing the
/// whole cache when they change rather than folding them into every
/// fingerprint (see [`TranscriptView::draw`] and
/// [`TranscriptView::set_styles`]). Width is a per-slot key.
///
/// Storing surfaces is safe today: no transcript entry participates in event
/// dispatch, so replaying a stored surface (whose `widget` stamp is `None`,
/// then re-stamped onto the outer [`CachingEntry`] by `draw_widget`) does not
/// break hit-testing.
///
/// Transcript-focus mode does not change this. The focused user message's
/// marker is a border painted into the bubble's own padding, so it is
/// per-entry render output folded into that entry's fingerprint, not a
/// `ListView`-level gutter. Entries stay non-interactive and the "no
/// interactive entries" assumption still holds.
struct EntryRenderCache {
    slots: HashMap<(AgentId, EntryId), CachedEntry>,
    /// The model incarnation the slots were built under. Entry ids restart
    /// whenever the model does, so slots of an older one are not stale, they
    /// belong to different entries that happen to share a key.
    generation: u64,
    /// Monotonic lookup counter stamped onto a slot's `last_used` on every
    /// access, so eviction can drop the coldest slot.
    tick: u64,
    /// Effectiveness/correctness instrumentation asserted by tests: a hit
    /// replayed a stored surface, a miss rebuilt it.
    hits: u64,
    misses: u64,
}

impl EntryRenderCache {
    fn new() -> EntryRenderCache {
        EntryRenderCache {
            slots: HashMap::new(),
            generation: 0,
            tick: 0,
            hits: 0,
            misses: 0,
        }
    }

    /// Drop every cached surface. Called when a view-wide render input
    /// changes (theme swap, a display toggle, a view switch), since those are
    /// not part of any per-entry fingerprint.
    fn clear(&mut self) {
        self.slots.clear();
    }

    /// Empty the cache when the model it was filled for is gone.
    ///
    /// The one invalidation no fingerprint can express. A fingerprint says
    /// whether an entry changed, and after a reset there is no old entry to
    /// have changed: `EntryId(0)` of the new incarnation is a different entry
    /// that happens to be filed where the old one was, and the fingerprint is
    /// a length proxy, so two short prompts agree. Checked here rather than at
    /// the callers because a caller that forgets shows the previous session's
    /// content, and the ones that used to remember could not cover the paths
    /// that do not draw.
    fn retire(&mut self, generation: u64) {
        if self.generation != generation {
            self.slots.clear();
            self.generation = generation;
        }
    }

    /// The cached surface for `key` when the slot's fingerprint and width both
    /// match (a HIT). Otherwise `None` (a MISS), and the caller rebuilds and
    /// calls [`insert`](Self::insert).
    ///
    /// `generation` is the model incarnation `key` belongs to, and a lookup
    /// under a new one empties the cache first (see [`Self::retire`]).
    fn get(
        &mut self,
        key: (AgentId, EntryId),
        generation: u64,
        fingerprint: u64,
        width: u16,
    ) -> Option<Surface> {
        self.retire(generation);
        self.tick += 1;
        let tick = self.tick;
        match self.slots.get_mut(&key) {
            Some(slot) if slot.fingerprint == fingerprint && slot.width == width => {
                slot.last_used = tick;
                self.hits += 1;
                Some(slot.surface.clone())
            }
            _ => {
                self.misses += 1;
                None
            }
        }
    }

    /// Store `surface` for `key` under `(fingerprint, width)`, replacing any
    /// prior slot for the key, and evict the coldest slot when over capacity.
    fn insert(
        &mut self,
        key: (AgentId, EntryId),
        generation: u64,
        fingerprint: u64,
        width: u16,
        surface: Surface,
    ) {
        self.retire(generation);
        let last_used = self.tick;
        self.slots.insert(
            key,
            CachedEntry {
                fingerprint,
                width,
                surface,
                last_used,
            },
        );
        if self.slots.len() > ENTRY_CACHE_CAPACITY {
            self.evict_coldest();
        }
    }

    /// Remove the least-recently-used slot. O(n) over the map, but only fires
    /// on an insert past capacity, and the map is bounded.
    fn evict_coldest(&mut self) {
        if let Some(key) = self
            .slots
            .iter()
            .min_by_key(|(_, slot)| slot.last_used)
            .map(|(key, _)| *key)
        {
            self.slots.remove(&key);
        }
    }
}

/// One cached per-entry text render: the entry's rendered rows plus the
/// `(fingerprint, width)` they were laid out for. A lookup hits only when both
/// match the live entry, so a slot never serves stale rows.
struct EntryTextSlot {
    fingerprint: u64,
    width: u16,
    rows: Rc<Vec<Vec<Cell>>>,
    /// Access tick of the last lookup that touched this slot, for LRU
    /// eviction.
    last_used: u64,
}

/// Memoizes the rendered rows (cells) of the active view's entries, keyed by
/// [`EntryId`] and validated by `(fingerprint, width)`.
///
/// Backs select-to-copy: extraction and the highlight lay out only the entries
/// a selection spans, on demand, and reuse the rows while the entry's
/// fingerprint and width hold. Owned as a plain field on [`TranscriptView`]
/// (not shared into the builder), so it needs no interior mutability. One slot
/// per entry, bounded by [`ENTRY_CACHE_CAPACITY`] with LRU eviction, so a long
/// append-only session cannot grow it without limit.
struct EntryTextCache {
    slots: HashMap<EntryId, EntryTextSlot>,
    /// The model incarnation the slots were built under, for the same reason
    /// [`EntryRenderCache::generation`] carries one, and more sharply: this key
    /// is an entry id alone.
    generation: u64,
    /// Monotonic lookup counter stamped onto a slot's `last_used` on every
    /// access, so eviction can drop the coldest slot.
    tick: u64,
}

impl EntryTextCache {
    fn new() -> EntryTextCache {
        EntryTextCache {
            slots: HashMap::new(),
            generation: 0,
            tick: 0,
        }
    }

    /// Drop every cached row set. Called when a view-wide render input
    /// changes (theme swap, a display toggle, a view switch, a session
    /// rebuild), since those are not part of any per-entry fingerprint. The
    /// view switch is what keeps the `EntryId`-only key safe: two views restart
    /// ids at 0, so their slots would collide without the clear.
    fn clear(&mut self) {
        self.slots.clear();
    }

    /// Empty the cache when the model it was filled for is gone, the same
    /// invalidation [`EntryRenderCache::retire`] performs and for the same
    /// reason. Select-to-copy reaches this cache without drawing, so a clear
    /// hung off the draw path would not cover it.
    fn retire(&mut self, generation: u64) {
        if self.generation != generation {
            self.slots.clear();
            self.generation = generation;
        }
    }

    /// The cached rows for `id` when the slot's fingerprint and width both
    /// match, else `None` (the caller then lays the entry out and inserts).
    ///
    /// `generation` is the model incarnation `id` belongs to, and a lookup
    /// under a new one empties the cache first (see [`Self::retire`]).
    fn get(
        &mut self,
        id: EntryId,
        generation: u64,
        fingerprint: u64,
        width: u16,
    ) -> Option<Rc<Vec<Vec<Cell>>>> {
        self.retire(generation);
        self.tick += 1;
        let tick = self.tick;
        match self.slots.get_mut(&id) {
            Some(slot) if slot.fingerprint == fingerprint && slot.width == width => {
                slot.last_used = tick;
                Some(Rc::clone(&slot.rows))
            }
            _ => None,
        }
    }

    /// Store `rows` for `id` under `(fingerprint, width)`, replacing any prior
    /// slot for the id, and evict the coldest slot when over capacity.
    fn insert(
        &mut self,
        id: EntryId,
        generation: u64,
        fingerprint: u64,
        width: u16,
        rows: Rc<Vec<Vec<Cell>>>,
    ) {
        self.retire(generation);
        let last_used = self.tick;
        self.slots.insert(
            id,
            EntryTextSlot {
                fingerprint,
                width,
                rows,
                last_used,
            },
        );
        if self.slots.len() > ENTRY_CACHE_CAPACITY {
            self.evict_coldest();
        }
    }

    fn evict_coldest(&mut self) {
        if let Some(id) = self
            .slots
            .iter()
            .min_by_key(|(_, slot)| slot.last_used)
            .map(|(id, _)| *id)
        {
            self.slots.remove(&id);
        }
    }
}

/// Lazily builds one row widget per transcript entry of the active view.
/// Shared with the [`ListView`] it feeds.
///
/// The widget it returns is a [`CachingEntry`]: `item_at_idx` computes only
/// the cheap [`entry_fingerprint`] here (it has the `ChatState` borrow but not
/// the draw width) and defers the real build+draw to the wrapper's `draw`,
/// which has the width and only rebuilds on a cache miss.
/// Which border chrome a user bubble carries, if any. Folded into the
/// per-entry render fingerprint so the cache re-renders on a border change.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum EntryBorder {
    None,
    /// The transcript-focus highlight, with the copy / thread key hint.
    Focus,
    /// The armed-thread highlight, with the forking / cancel hint.
    Fork,
}

struct EntryBuilder {
    chat: Rc<RefCell<ChatState>>,
    activity: Rc<RefCell<FocusedTranscript>>,
    styles: Rc<TranscriptStyles>,
    cache: Rc<RefCell<EntryRenderCache>>,
    /// The transcript-focus flag, shared with [`TranscriptView`] and the
    /// keymap host context. Read live so the focus border tracks the current
    /// mode. The transcript is the single writer.
    focus_mode: Rc<std::cell::Cell<bool>>,
    /// The armed-thread message id, shared with the Shell (its single writer).
    /// Read live so the thread border stays on the forked-from message while
    /// the editor, not the transcript, holds focus. `Some` iff a thread is
    /// armed.
    fork_armed: Rc<RefCell<Option<crate::fork::ThreadDraft>>>,
    /// The pre-styled focus hint (`y to copy  •  b to fork`) and the
    /// fork hint (`forking  •  Esc to cancel`), resolved once through the
    /// keybinding data. Shared by `Rc` so each `CachingEntry` clones a handle
    /// rather than the spans.
    copy_label: Rc<Vec<TextSpan>>,
    fork_label: Rc<Vec<TextSpan>>,
    /// The per-session image store, shared with [`TranscriptView`] and the
    /// host loop. `item_at_idx` reads it for a tool-result image's transmitted
    /// id and records visible-but-untransmitted images as pending; the host
    /// drains that pending set after the frame to transmit them.
    image_store: Rc<RefCell<ImageStore>>,
    /// The global display flags, shared with [`TranscriptView`] and the shell.
    display: Rc<RefCell<TranscriptDisplay>>,
}

impl EntryBuilder {
    /// The border an entry carries this frame. The armed-thread highlight wins
    /// over the focus highlight: arming moves focus off the transcript, but the
    /// box must stay on the forked-from message. Only user bubbles border.
    fn border_for(&self, entry: &Entry, idx: usize, cursor: usize) -> EntryBorder {
        let EntryKind::User(user) = &entry.kind else {
            return EntryBorder::None;
        };
        if self
            .fork_armed
            .borrow()
            .as_ref()
            .is_some_and(|draft| matches!(&draft.target, aj_wire::ForkPoint::Before(id) if user.message_id.as_ref() == Some(id)))
        {
            EntryBorder::Fork
        } else if self.focus_mode.get() && idx == cursor {
            EntryBorder::Focus
        } else {
            EntryBorder::None
        }
    }

    /// How a tool-result image `entry` should render this frame.
    ///
    /// `images_enabled` is `styles.images && display.show_image_in_terminal`,
    /// computed by the caller. Returns [`ImageRender::Disabled`] when images are
    /// off or `entry` is not a tool-result image, which draws the text
    /// fallback. Otherwise returns [`ImageRender::Transmitted`] when the store
    /// has an id, [`ImageRender::Failed`] when a prior transmit gave up (the
    /// text fallback again, never retried), or records the entry as pending and
    /// returns [`ImageRender::Pending`] (the blank reserve for one frame).
    /// Recording
    /// the key on a visible-but-untransmitted image is what makes transmission
    /// lazy: only entries drawn this frame get recorded, and the host transmits
    /// them after the frame.
    fn resolve_image(&self, agent: AgentId, entry: &Entry, images_enabled: bool) -> ImageRender {
        if !images_enabled {
            return ImageRender::Disabled;
        }
        let EntryKind::Tool(tool) = &entry.kind else {
            return ImageRender::Disabled;
        };
        if !matches!(tool.details, Some(ToolDetails::Image { .. })) {
            return ImageRender::Disabled;
        }
        // Bind the reads before the mutable borrow: holding the shared
        // `borrow()` across the `borrow_mut()` below would panic.
        let resolved = {
            let store = self.image_store.borrow();
            if let Some(id) = store.get(agent, entry.id) {
                Some(ImageRender::Transmitted(id))
            } else if store.is_failed(agent, entry.id) {
                Some(ImageRender::Failed)
            } else {
                None
            }
        };
        match resolved {
            Some(render) => render,
            None => {
                self.image_store
                    .borrow_mut()
                    .record_pending(agent, entry.id);
                ImageRender::Pending
            }
        }
    }
}

impl Builder for EntryBuilder {
    fn item_at_idx(&self, idx: usize, cursor: usize) -> Option<WidgetRef> {
        let chat = self.chat.borrow();
        let display = *self.display.borrow();
        let agent = chat.active_view();
        let entry = chat.transcript(agent)?.entries().get(idx)?;
        // The bubble border is per-cursor / per-thread chrome, not entry
        // content, so fold it into the fingerprint. Without this the cache
        // would replay a stale bordered or unbordered surface when focus or the
        // armed thread moves. Folding it in re-renders exactly the entry
        // gaining and the entry losing the border and leaves the rest cache
        // hits.
        let border = self.border_for(entry, idx, cursor);
        // Resolve how this entry's tool-result image renders. Images are on
        // only when the terminal supports them (`styles.images`, the caps
        // probe) and the user has not turned them off
        // (`show_image_in_terminal`). Resolving both here keeps the gate on one
        // seam. Recording a visible-but-untransmitted image as pending is what
        // makes transmission lazy: only entries drawn this frame get recorded.
        let images_enabled = self.styles.images
            && display.show_image_in_terminal
            && self.activity.borrow().shows_body(entry.id);
        let image = self.resolve_image(agent, entry, images_enabled);
        let mut hasher = DefaultHasher::new();
        entry_fingerprint(entry, &chat).hash(&mut hasher);
        self.activity.borrow().hash(entry.id, &mut hasher);
        border.hash(&mut hasher);
        // Fold the image render state so the entry rebuilds the frame its
        // transmit resolves: `Pending` -> `Transmitted` places the image and
        // `Pending` -> `Failed` swaps the blank reserve for text. `Disabled`
        // and `Pending` fold identically. The config toggle between them rides
        // the wholesale `GlobalRenderInputs` clear instead.
        image.render_tag().hash(&mut hasher);
        let fingerprint = hasher.finish();
        // A Running sub-agent box animates its glyph off the wall-clock, so it
        // must rebuild on every redraw, not just when its fingerprint changes.
        // We bypass the cache for it rather than fold the clock into the
        // fingerprint. The rebuild is cheap (a title and one activity line, no
        // markdown), and the redraw pump ticks while any sub-agent runs.
        let bypass_cache =
            matches!(&entry.kind, EntryKind::SubAgent(s) if s.status == SubAgentStatus::Running);
        Some(Rc::new(RefCell::new(CachingEntry {
            cache: Rc::clone(&self.cache),
            chat: Rc::clone(&self.chat),
            activity: Rc::clone(&self.activity),
            styles: Rc::clone(&self.styles),
            display,
            agent,
            entry_id: entry.id,
            fingerprint,
            generation: chat.generation(),
            border,
            bypass_cache,
            copy_label: Rc::clone(&self.copy_label),
            fork_label: Rc::clone(&self.fork_label),
            image,
        })))
    }
}

/// A per-entry list item that memoizes its drawn surface in the shared
/// [`EntryRenderCache`].
///
/// The cache key needs the draw width, which `item_at_idx` does not have, so
/// the builder hands back one of these carrying the pre-computed fingerprint
/// and the `Rc` handles. The real build+draw happens here, in `draw`, and only
/// on a cache miss, so a hit skips both.
struct CachingEntry {
    cache: Rc<RefCell<EntryRenderCache>>,
    chat: Rc<RefCell<ChatState>>,
    activity: Rc<RefCell<FocusedTranscript>>,
    styles: Rc<TranscriptStyles>,
    /// The display flags `item_at_idx` observed, so the miss-path build uses
    /// the same values the cache was validated against.
    display: TranscriptDisplay,
    agent: AgentId,
    entry_id: EntryId,
    fingerprint: u64,
    /// The model incarnation `entry_id` belongs to. Read under the same borrow
    /// as the fingerprint, so the pair always describes one observation.
    generation: u64,
    /// Which border this entry's bubble gets on the miss-path build. Already
    /// folded into `fingerprint`.
    border: EntryBorder,
    /// Whether to skip the render cache and rebuild on every draw. Set for a
    /// `Running` sub-agent box, whose spinner glyph advances on the wall-clock
    /// and so cannot be served from a fingerprint-keyed surface.
    bypass_cache: bool,
    /// The hint spans shown on the border's bottom edge: `copy_label` for a
    /// focus border, `fork_label` for a thread border. Both are held so the
    /// miss-path build picks by `border` without another lookup.
    copy_label: Rc<Vec<TextSpan>>,
    fork_label: Rc<Vec<TextSpan>>,
    /// How this entry's tool-result image renders this frame. Already folded
    /// into `fingerprint` via its transmitted id, so the cached surface flips
    /// when the id arrives. `Disabled` (images off or non-image) and `Pending`
    /// carry no id, so the config toggle between them relies on the wholesale
    /// `GlobalRenderInputs` clear, not this fingerprint.
    image: ImageRender,
}

impl Widget for CachingEntry {
    fn draw(&mut self, ctx: &DrawContext) -> Surface {
        let width = ctx.max.width.unwrap_or(ctx.min.width);
        let key = (self.agent, self.entry_id);

        // HIT: the stored surface was drawn for this fingerprint and width, so
        // replay it verbatim. Bind the lookup to a `let` so the cache's
        // `RefMut` is released before the miss path re-borrows it. A
        // bypass entry (an animated Running box) always rebuilds.
        if !self.bypass_cache {
            let cached = self
                .cache
                .borrow_mut()
                .get(key, self.generation, self.fingerprint, width);
            if let Some(surface) = cached {
                return surface;
            }
        }

        // MISS: rebuild the real widget and draw it. The `item_at_idx` chat
        // borrow is already dropped (draw_builder resolves the WidgetRef, then
        // draw_widget draws it), so this re-borrow never overlaps.
        let surface = {
            let chat = self.chat.borrow();
            let Some(entry) = chat
                .transcript(self.agent)
                .and_then(|t| t.get(self.entry_id))
            else {
                // Append-only transcripts mean the entry can't vanish; return
                // an empty surface defensively rather than panic.
                return Surface::empty();
            };
            // The border is threaded only for a focused or thread-armed user
            // message, with its matching hint on the bottom edge. Every other
            // entry builds unbordered.
            let label = match self.border {
                EntryBorder::None => None,
                EntryBorder::Focus => Some(self.copy_label.as_slice()),
                EntryBorder::Fork => Some(self.fork_label.as_slice()),
            };
            self.activity.borrow_mut().draw(
                entry,
                &chat,
                self.display,
                &self.styles,
                label,
                self.image,
                ctx,
            )
        };
        // A bypass entry is never stored, so it can't strand a stale slot when
        // its glyph advances or when it later concludes and becomes cacheable.
        if !self.bypass_cache {
            self.cache.borrow_mut().insert(
                key,
                self.generation,
                self.fingerprint,
                width,
                surface.clone(),
            );
        }
        surface
    }
}

/// A layout-free hash of the cheap per-entry fields that change an entry's
/// rendered surface. The render cache keys a slot's validity on this: if the
/// fingerprint (and the draw width) match the live entry, the stored surface
/// is replayed instead of rebuilt.
///
/// Philosophy: over-fingerprint. A field we forget shows stale content (a real
/// bug); a field we include that doesn't affect rendering only costs a
/// harmless rebuild. View-wide render inputs (the [`TranscriptDisplay`]
/// flags, the active view, the theme, the draw width) are NOT hashed here:
/// the cache clears wholesale when they change, and width is a per-slot key.
fn entry_fingerprint(entry: &Entry, chat: &ChatState) -> u64 {
    let mut hasher = DefaultHasher::new();
    fingerprint_into(entry, chat, &mut hasher);
    hasher.finish()
}

/// Fold `entry`'s render-affecting fields into `hasher`. Split out from
/// [`entry_fingerprint`] so the sub-agent arm can recurse into its child
/// entries with the same logic.
fn fingerprint_into(entry: &Entry, chat: &ChatState, hasher: &mut DefaultHasher) {
    // A per-kind tag so identical numeric payloads across kinds never collide.
    match &entry.kind {
        EntryKind::Assistant(a) => {
            0u8.hash(hasher);
            assistant_fingerprint(a, hasher);
        }
        EntryKind::Tool(t) => {
            1u8.hash(hasher);
            tool_fingerprint(t, chat, hasher);
        }
        EntryKind::User(u) => {
            2u8.hash(hasher);
            u.joined_text().len().hash(hasher);
        }
        EntryKind::SubAgent(s) => {
            3u8.hash(hasher);
            subagent_fingerprint(s, hasher);
        }
        EntryKind::Compaction(c) => {
            4u8.hash(hasher);
            c.summary.len().hash(hasher);
            c.tokens_before.hash(hasher);
            c.tokens_after.hash(hasher);
        }
        // A notice can be rewritten in place (a re-served state notice, a
        // connection outage reporting its latest attempt), and a rewrite may
        // keep the text's length, so the text itself is hashed.
        EntryKind::Notice(n) => {
            5u8.hash(hasher);
            notice_level_tag(n.level).hash(hasher);
            n.text.hash(hasher);
        }
        // A usage row is rewritten in place when its source's usage is
        // re-applied, so the rendered line itself is hashed.
        EntryKind::RoundUsage(u) => {
            6u8.hash(hasher);
            u.line().hash(hasher);
        }
        EntryKind::TaskNotification(n) => {
            7u8.hash(hasher);
            n.body.len().hash(hasher);
            // The outcome drives the bubble tint, so fold in a
            // per-outcome discriminant.
            task_outcome_tag(&n.outcome).hash(hasher);
        }
    }
}

/// Assistant / reasoning fields: the content-block count, a per-block tag (so
/// a block changing kind is caught), the summed text and thinking byte
/// lengths, the thinking `redacted` flag (which flips the placeholder text
/// without changing its length), and `finalized`. `show_thinking_block` is a
/// global clear, so it is not folded in.
fn assistant_fingerprint(a: &AssistantEntry, hasher: &mut DefaultHasher) {
    a.message.content.len().hash(hasher);
    let mut text_len = 0usize;
    let mut thinking_len = 0usize;
    for block in &a.message.content {
        match block {
            AssistantContent::Text(t) => {
                0u8.hash(hasher);
                text_len += t.text.len();
            }
            AssistantContent::Thinking(t) => {
                1u8.hash(hasher);
                t.redacted.hash(hasher);
                thinking_len += t.thinking.len();
            }
            AssistantContent::ToolCall(_) => 2u8.hash(hasher),
        }
    }
    text_len.hash(hasher);
    thinking_len.hash(hasher);
    a.finalized.hash(hasher);
}

/// Tool-cell fields: the status (plus `is_error`), the details
/// presence, the details variant discriminant with a per-variant size proxy,
/// and the badge task's live status (which drives the badge text and the cell
/// tint and changes over the cell's life). `tools_expanded` is a global clear.
///
/// The header also renders `entry.tool` and `entry.args`, and the badge gating
/// reads the task's `kind`. None are folded in: all three are fixed when the
/// cell is appended (`ToolExecutionStart` carries the fully-validated args, and
/// a task's `kind` is set at `TaskStart`) and never mutate for a given entry
/// id, so the first miss captures them for good. If a future change lets tool
/// args stream into an existing cell, they must move into the fingerprint.
fn tool_fingerprint(t: &ToolEntry, chat: &ChatState, hasher: &mut DefaultHasher) {
    match t.status {
        ToolStatus::Running => 0u8.hash(hasher),
        ToolStatus::Done { is_error } => {
            1u8.hash(hasher);
            is_error.hash(hasher);
        }
    }
    match &t.details {
        None => 0u8.hash(hasher),
        Some(details) => {
            1u8.hash(hasher);
            details_fingerprint(details, hasher);
        }
    }
    let badge_id = t.task_id();
    badge_id.hash(hasher);
    if badge_id.is_some() {
        let status = t.launched_task(chat.tasks()).map(|info| info.status);
        task_status_fingerprint(status, hasher);
    }
}

/// The details variant discriminant plus enough payload content to invalidate
/// every rendered change. Streaming text uses length proxies because it only
/// grows. Immutable canonical diffs use their precomputed content fingerprint.
fn details_fingerprint(details: &ToolDetails, hasher: &mut DefaultHasher) {
    match details {
        ToolDetails::Text { summary, body } => {
            0u8.hash(hasher);
            summary.len().hash(hasher);
            body.len().hash(hasher);
        }
        ToolDetails::Diff(diff) => {
            1u8.hash(hasher);
            diff.content_fingerprint().hash(hasher);
        }
        ToolDetails::Bash {
            command,
            stdout,
            stderr,
            exit_code,
            truncated,
            full_output_path,
            stdout_truncation,
            stderr_truncation,
            task_id,
        } => {
            2u8.hash(hasher);
            command.len().hash(hasher);
            stdout.len().hash(hasher);
            stderr.len().hash(hasher);
            exit_code.hash(hasher);
            truncated.hash(hasher);
            full_output_path
                .as_ref()
                .map(|p| p.as_os_str().len())
                .hash(hasher);
            truncation_fingerprint(stdout_truncation, hasher);
            truncation_fingerprint(stderr_truncation, hasher);
            task_id.hash(hasher);
        }
        ToolDetails::SubAgentReport {
            agent_id,
            task,
            report,
        } => {
            3u8.hash(hasher);
            agent_id.hash(hasher);
            task.len().hash(hasher);
            report.len().hash(hasher);
        }
        ToolDetails::Image {
            summary,
            mime_type,
            original_dimensions,
            displayed_dimensions,
        } => {
            5u8.hash(hasher);
            summary.len().hash(hasher);
            mime_type.len().hash(hasher);
            original_dimensions.hash(hasher);
            displayed_dimensions.hash(hasher);
        }
        ToolDetails::Json(value) => {
            6u8.hash(hasher);
            json_fingerprint(value, hasher);
        }
    }
}

/// A per-stream truncation summary's presence plus the numeric fields that
/// feed its marker line.
fn truncation_fingerprint(t: &Option<BashStreamTruncation>, hasher: &mut DefaultHasher) {
    match t {
        None => 0u8.hash(hasher),
        Some(t) => {
            1u8.hash(hasher);
            t.total_lines.hash(hasher);
            t.total_bytes.hash(hasher);
            t.output_lines.hash(hasher);
            t.output_bytes.hash(hasher);
            t.last_line_partial.hash(hasher);
            t.last_line_bytes.hash(hasher);
            match t.truncated_by {
                TruncationCause::Lines => 0u8,
                TruncationCause::Bytes => 1u8,
            }
            .hash(hasher);
        }
    }
}

/// Structure-only hash of a JSON value: the variant tag, the scalar value (for
/// number/bool/string, so `1` and `2` don't collide), and container lengths,
/// recursing into children. Layout-free and allocation-light.
fn json_fingerprint(value: &Value, hasher: &mut DefaultHasher) {
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(b) => {
            1u8.hash(hasher);
            b.hash(hasher);
        }
        Value::Number(n) => {
            2u8.hash(hasher);
            n.to_string().hash(hasher);
        }
        Value::String(s) => {
            3u8.hash(hasher);
            s.hash(hasher);
        }
        Value::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
            for item in items {
                json_fingerprint(item, hasher);
            }
        }
        Value::Object(map) => {
            5u8.hash(hasher);
            map.len().hash(hasher);
            for (key, val) in map {
                key.hash(hasher);
                json_fingerprint(val, hasher);
            }
        }
    }
}

/// Sub-agent box fields, hashed by full value. The box renders from this
/// metadata, not the child transcript, so the fingerprint keys on the exact
/// inputs a concluded box reads: the status tag, the task, the report, the
/// latest-activity line, and the background flag.
///
/// The report and activity strings are hashed by full value, not a length
/// proxy, because a same-length activity transition (for example `bash` to
/// `grep`) must still invalidate the cache, otherwise a stale line survives.
///
/// A `Running` box bypasses the render cache entirely (its glyph animates on
/// the wall-clock, see `CachingEntry`), so this fingerprint only actually
/// gates a concluded box's cached surface.
fn subagent_fingerprint(s: &SubAgentEntry, hasher: &mut DefaultHasher) {
    match s.status {
        SubAgentStatus::Running => 0u8.hash(hasher),
        SubAgentStatus::Done => 1u8.hash(hasher),
        SubAgentStatus::Truncated => 2u8.hash(hasher),
        SubAgentStatus::Failed => 3u8.hash(hasher),
        SubAgentStatus::AtFork => 4u8.hash(hasher),
    }
    s.task.hash(hasher);
    s.tool_name.hash(hasher);
    s.report.hash(hasher);
    s.latest_activity.hash(hasher);
    s.background.hash(hasher);
}

fn notice_level_tag(level: NoticeLevel) -> u8 {
    match level {
        NoticeLevel::Info => 0,
        NoticeLevel::Warning => 1,
        NoticeLevel::Error => 2,
    }
}

fn task_status_fingerprint(status: Option<TaskStatus>, hasher: &mut DefaultHasher) {
    match status {
        None => 0u8.hash(hasher),
        Some(TaskStatus::Running) => 1u8.hash(hasher),
        Some(TaskStatus::Killed) => 2u8.hash(hasher),
        Some(TaskStatus::Exited(code)) => {
            // The exit code drives the badge text and the cell tint, so fold
            // it in. `Option<i32>` hashes directly.
            3u8.hash(hasher);
            code.hash(hasher);
        }
        Some(TaskStatus::CaptureFailed(code)) => {
            4u8.hash(hasher);
            code.hash(hasher);
        }
    }
}

/// A built per-entry widget. One enum instead of a boxed trait
/// object so the `ListView` path can wrap each concrete type in its
/// own `WidgetRef` (the unsize coercion needs the concrete type).
pub(crate) enum EntryWidget {
    Bubble(Bubble),
    Rich(RichText),
    Markdown(MarkdownView),
    SubAgent(SubAgentBox),
}

impl EntryWidget {
    /// Erase to a boxed widget, applying the shared one-column left indent
    /// every transcript entry carries.
    ///
    /// The tinted bubble and sub-agent box entries already inset their content
    /// by `PADDING_X` over a full-width background, so they are boxed as-is.
    /// The background-less rich and markdown entries paint from column zero, so
    /// we wrap them in a `Padding` that shifts their content right by
    /// `PADDING_X`, leaving a true blank first column (no background) which
    /// semantic selection skips.
    ///
    /// NOTE: an untinted or too-narrow bubble falls back to a flush plain
    /// render at column zero, so it is not indented here. That path is not a
    /// live top-level entry (a top-level tool bubble is always tinted and
    /// rendered wide), so it does not break the transcript's alignment today.
    pub(crate) fn into_indented_boxed(self) -> Box<dyn Widget> {
        match self {
            EntryWidget::Bubble(b) => Box::new(b),
            EntryWidget::SubAgent(b) => Box::new(b),
            EntryWidget::Rich(r) => Box::new(indent_entry(r)),
            EntryWidget::Markdown(m) => Box::new(indent_entry(m)),
        }
    }
}

/// Wrap a background-less entry widget in the shared left indent, matching the
/// column-one text start of the bubble entries.
fn indent_entry<W: Widget + 'static>(widget: W) -> Padding {
    Padding {
        child: Rc::new(RefCell::new(widget)),
        padding: PadValues {
            left: PADDING_X,
            ..PadValues::default()
        },
    }
}

/// Build the widget for one transcript entry.
///
/// `focus` carries the pre-styled copy-key hint when this entry is the focused
/// user message, marking its bubble with the focus border.
/// It is `None` for every other entry and every non-`User` kind ignores it.
///
/// `image` is how a tool-result image entry renders this frame, resolved from
/// the capability-and-config gate and the shared image store by the caller.
/// Only the `Tool` arm reads it.
pub(crate) fn build_entry_widget(
    entry: &Entry,
    chat: &ChatState,
    display: TranscriptDisplay,
    styles: &TranscriptStyles,
    focus: Option<&[TextSpan]>,
    image: ImageRender,
) -> EntryWidget {
    match &entry.kind {
        EntryKind::Tool(tool) => {
            let untracked = std::collections::BTreeMap::new();
            let tasks = if tool.launched_task(chat.tasks()).is_some() {
                chat.tasks()
            } else {
                &untracked
            };
            EntryWidget::Bubble(build_tool_cell(
                tool,
                tasks,
                display.tools_expanded,
                display.transcript_mode == aj_conf::TranscriptMode::Compact,
                display.syntax_highlight,
                styles,
                image,
            ))
        }
        EntryKind::User(user) => EntryWidget::Bubble(build_user_bubble(user, styles, focus)),
        EntryKind::TaskNotification(n) => {
            EntryWidget::Bubble(build_task_notification(n, display.tools_expanded, styles))
        }
        EntryKind::SubAgent(s) => EntryWidget::SubAgent(build_subagent_box(
            s,
            display.tools_expanded,
            display.syntax_highlight,
            styles,
        )),
        // Assistant prose and the expanded compaction summary render as
        // markdown through the width-aware `MarkdownView`.
        EntryKind::Assistant(a) => EntryWidget::Markdown(build_assistant_markdown(
            a,
            display.show_thinking_block,
            display.syntax_highlight,
            styles,
        )),
        EntryKind::Compaction(c) => EntryWidget::Markdown(build_compaction_markdown(
            c,
            display.tools_expanded,
            display.syntax_highlight,
            styles,
        )),
        // Token-usage rows are hidden when the toggle is off. They render as
        // an empty (zero-height) rich text rather than being dropped from the
        // list, so the entry index stays aligned with selection and focus,
        // which key on it.
        EntryKind::RoundUsage(_) if !display.show_token_usage => {
            EntryWidget::Rich(RichText::new(Vec::new()))
        }
        _ => EntryWidget::Rich(RichText::new(entry_spans(entry, styles))),
    }
}

/// Build the user-message bubble: the full message under the
/// user-message tint, with no `> ` prefix (the tint is the entire
/// visual cue, which also keeps the text cleanly copy-pasteable).
///
/// When `focus` is `Some`, the bubble carries the focus border in the
/// `borderAccent` color, with the supplied copy-key hint on its bottom edge.
fn build_user_bubble(
    user: &UserEntry,
    styles: &TranscriptStyles,
    focus: Option<&[TextSpan]>,
) -> Bubble {
    let span = |text: String, style: Style| TextSpan {
        text,
        style,
        ..TextSpan::default()
    };
    let text = user.joined_text();
    let mut spans = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            spans.push(span("\n".into(), styles.user));
        }
        spans.push(span(line.to_string(), styles.user));
    }
    let bubble = Bubble::entry(spans, styles.user_message_bg, styles.text);
    match focus {
        Some(label) => bubble.with_border(BubbleBorder {
            color: styles.border_accent,
            label: label.to_vec(),
        }),
        None => bubble,
    }
}

/// Build a task-notification bubble: the notice body under an
/// outcome-tinted surface, styled like a tool cell rather than a user
/// prompt.
///
/// The tint reflects the outcome (success vs did-not-succeed), matching
/// how a tool cell tints by status. A long notice folds to its first
/// [`NOTIFICATION_COLLAPSED_LINES`] source lines plus a dim expand hint,
/// expanding together with tool output under the global
/// `tools_expanded` flag. The body embeds captured task output, so it
/// runs through [`sanitize_terminal_output`].
fn build_task_notification(
    notification: &TaskNotificationEntry,
    expanded: bool,
    styles: &TranscriptStyles,
) -> Bubble {
    let span = |text: String, style: Style| TextSpan {
        text,
        style,
        ..TextSpan::default()
    };
    let text = sanitize_terminal_output(&notification.body);
    let mut lines: Vec<&str> = text.lines().collect();
    let fold = !expanded && lines.len() > NOTIFICATION_COLLAPSED_LINES;
    let hint = fold.then(|| {
        let more = lines.len() - NOTIFICATION_COLLAPSED_LINES;
        lines.truncate(NOTIFICATION_COLLAPSED_LINES);
        expand_hint(more, HintKind::More)
    });
    let mut spans = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            spans.push(span("\n".into(), styles.text));
        }
        spans.push(span((*line).to_string(), styles.text));
    }
    if let Some(hint) = hint {
        spans.push(span("\n".into(), styles.text));
        spans.push(span(hint, styles.dim));
    }
    let bg = task_notification_bg(&notification.outcome, styles);
    Bubble::entry(spans, bg, styles.text)
}

/// The bubble tint for a task notification's outcome, matching the
/// launching tool cell: a command that ran to completion reads as a done
/// cell whatever its exit code, and only a task that broke or was killed
/// reads as an errored one.
fn task_notification_bg(outcome: &TaskOutcome, styles: &TranscriptStyles) -> Color {
    match outcome {
        TaskOutcome::Succeeded | TaskOutcome::Failed { code: Some(_) } => styles.tool_success_bg,
        TaskOutcome::Failed { code: None } | TaskOutcome::Killed => styles.tool_error_bg,
    }
}

/// Stable per-outcome discriminant folded into an entry's fingerprint,
/// since the outcome drives the bubble tint.
fn task_outcome_tag(outcome: &TaskOutcome) -> u8 {
    match outcome {
        TaskOutcome::Succeeded => 0,
        TaskOutcome::Failed { code: None } => 1,
        TaskOutcome::Killed => 2,
        TaskOutcome::Failed { code: Some(_) } => 3,
    }
}

/// The pre-styled shortcut hint shown on the focused-message border's bottom
/// edge, resolved through the keybinding data so the keys are never literals.
/// Each key renders in the accent color and the rest muted, the way an overlay
/// styles the key hints in its chrome. Both the copy and fork shortcuts share
/// the one line (`y to copy  •  b to fork`).
fn copy_label_spans(styles: &TranscriptStyles) -> Vec<TextSpan> {
    let copy_key = action_shortcut(ACTION_COPY_MESSAGE).unwrap_or_default();
    let fork_key = action_shortcut(ACTION_FORK_MESSAGE).unwrap_or_default();
    let key_span = |text: String| TextSpan {
        text,
        style: styles.accent,
        ..TextSpan::default()
    };
    let dim_span = |text: &str| TextSpan {
        text: text.into(),
        style: styles.dim,
        ..TextSpan::default()
    };
    vec![
        key_span(copy_key),
        dim_span(" to copy"),
        dim_span("  •  "),
        key_span(fork_key),
        dim_span(" to fork"),
    ]
}

/// The hint shown on an armed-thread bubble's border, mirroring the focus
/// hint's styling: the status word and the key in accent, the rest muted.
/// Cancelling a thread is the bare Esc key (no bound action), so we spell its
/// label through `format_keybinding` rather than a raw literal, keeping it
/// coherent with every other Esc hint.
fn fork_label_spans(styles: &TranscriptStyles) -> Vec<TextSpan> {
    let accent_span = |text: &str| TextSpan {
        text: text.into(),
        style: styles.accent,
        ..TextSpan::default()
    };
    let dim_span = |text: &str| TextSpan {
        text: text.into(),
        style: styles.dim,
        ..TextSpan::default()
    };
    vec![
        accent_span("forking"),
        dim_span("  •  "),
        accent_span(&format_keybinding("escape")),
        dim_span(" to cancel"),
    ]
}

/// Build the styled spans for one entry that renders through [`RichText`]
/// (notices and usage), ending in a blank spacer row so consecutive entries
/// don't visually collide.
///
/// Other entries use dedicated widgets and return no content here.
fn entry_spans(entry: &Entry, styles: &TranscriptStyles) -> Vec<TextSpan> {
    let span = |text: String, style: Style| TextSpan {
        text,
        style,
        ..TextSpan::default()
    };
    let mut spans = match &entry.kind {
        // These render through a dedicated widget: user and tool entries
        // through a bubble, assistant prose and compaction summaries through
        // a `MarkdownView`. The builder never routes them here, so these arms
        // only keep the match total.
        EntryKind::User(_)
        | EntryKind::Assistant(_)
        | EntryKind::Tool(_)
        | EntryKind::TaskNotification(_)
        | EntryKind::Compaction(_)
        | EntryKind::SubAgent(_) => Vec::new(),
        // Notice and usage rows render as plain rich text. The shared
        // one-column left indent is applied when the entry is boxed (see
        // `into_indented_boxed`), so it covers wrapped continuation lines too
        // and we add no leading space here.
        EntryKind::Notice(n) => {
            let style = match n.level {
                NoticeLevel::Info => styles.dim,
                NoticeLevel::Warning => styles.warning,
                NoticeLevel::Error => styles.error,
            };
            // Parse any SGR strikethrough markers (the context notice strikes a
            // disabled skill's row) into struck spans. Text with no markers
            // yields a single span, so this is safe for every notice.
            strikethrough_spans(&n.text, style)
        }
        EntryKind::RoundUsage(u) => vec![span(u.line(), styles.dim)],
    };
    // Normalize away trailing newlines so the spacer below yields
    // exactly one blank row regardless of how the content ends.
    if let Some(last) = spans.last_mut() {
        let trimmed = last.text.trim_end_matches('\n').len();
        last.text.truncate(trimmed);
    }
    // A trailing "\n\n" adds one empty hard line, which the wrap
    // engine renders as a blank spacer row.
    spans.push(span("\n\n".to_string(), styles.text));
    spans
}

/// Display label of the thinking-toggle chord shown on collapsed thinking
/// blocks, resolved from the shared binding data, so it reflects a user
/// `[keybindings]` override. This is the `aj.thinking.toggle` chord (default
/// `alt+t`), distinct from the tools-expand chord in
/// [`crate::tool_cell::EXPAND_KEY_LABEL`].
static THINKING_EXPAND_KEY_LABEL: LazyLock<String> = LazyLock::new(|| {
    action_shortcut(ACTION_THINKING_TOGGLE).expect("aj.thinking.toggle has a default chord")
});

/// Build the [`MarkdownView`] for an assistant entry: one segment per content
/// block, in order.
///
/// Plain text renders under the normal text style; thinking blocks under the
/// thinking style (its own color plus italic). Tool calls render as their own
/// `Tool` transcript entries, so the inline block is skipped here to avoid
/// duplicating them. Redacted and (when `show_thinking` is off) hidden thinking
/// collapse to their placeholders, matching the plain-text renderer they
/// replace.
fn build_assistant_markdown(
    a: &AssistantEntry,
    show_thinking: bool,
    syntax_highlight: bool,
    styles: &TranscriptStyles,
) -> MarkdownView {
    build_assistant_blocks(&a.message.content, show_thinking, syntax_highlight, styles)
}

fn build_assistant_blocks(
    blocks: &[AssistantContent],
    show_thinking: bool,
    syntax_highlight: bool,
    styles: &TranscriptStyles,
) -> MarkdownView {
    let text_opts = RenderOpts {
        hyperlinks: styles.hyperlinks,
        default_emphasis: Emphasis::default(),
        syntax_highlight,
    };
    // Thinking prose renders italic by default, the same emphasis `aj` applies
    // to a thinking block's markdown.
    let thinking_opts = RenderOpts {
        hyperlinks: styles.hyperlinks,
        default_emphasis: Emphasis {
            italic: true,
            ..Emphasis::default()
        },
        syntax_highlight,
    };
    let mut segments = Vec::new();
    for block in blocks {
        let segment = match block {
            AssistantContent::Text(t) => MarkdownSegment {
                text: t.text.clone(),
                opts: text_opts.clone(),
                base_style: styles.text,
            },
            AssistantContent::Thinking(t) if t.redacted => MarkdownSegment {
                text: format!("[Redacted thinking: {}]", t.thinking),
                opts: thinking_opts.clone(),
                base_style: styles.thinking,
            },
            // A collapsed thinking block carries the expand-key hint only when
            // it has a body worth revealing. A body-less block (signed-but-empty
            // thinking, or a provider that omits the transcript) collapses to a
            // bare placeholder so we do not advertise a toggle that reveals
            // nothing.
            AssistantContent::Thinking(t) if !show_thinking => {
                let text = if t.thinking.is_empty() {
                    "Thinking…".to_string()
                } else {
                    format!("Thinking… ({} to expand)", *THINKING_EXPAND_KEY_LABEL)
                };
                MarkdownSegment {
                    text,
                    opts: thinking_opts.clone(),
                    base_style: styles.thinking,
                }
            }
            AssistantContent::Thinking(t) => MarkdownSegment {
                text: format!("Thinking: {}", t.thinking),
                opts: thinking_opts.clone(),
                base_style: styles.thinking,
            },
            AssistantContent::ToolCall(_) => continue,
        };
        segments.push(segment);
    }
    MarkdownView::new(segments, Vec::new(), styles.markdown)
}

/// Build the [`MarkdownView`] for a compaction entry: a dim plain header above
/// the markdown-rendered summary.
///
/// The header stays a plain (non-markdown) leading row so its token glyphs
/// survive verbatim, carrying the `(<key> to expand)` hint while collapsed.
/// Folding rides the global `tools_expanded` flag, the same one tool
/// bodies honor, so a summary expands and collapses together with tool results
/// under one keystroke. The summary renders as a markdown segment only once
/// expanded and non-empty. The shared one-column left indent is applied when
/// the entry is boxed (see `into_indented_boxed`).
fn build_compaction_markdown(
    c: &CompactionEntry,
    tools_expanded: bool,
    syntax_highlight: bool,
    styles: &TranscriptStyles,
) -> MarkdownView {
    let mut header = compaction_header(c.tokens_before, c.tokens_after);
    if !tools_expanded && !c.summary.is_empty() {
        let key = EXPAND_KEY_LABEL.as_str();
        header.push_str(&format!(" ({key} to expand)"));
    }
    let leading = vec![TextSpan {
        text: header,
        style: styles.dim,
        ..TextSpan::default()
    }];
    let mut segments = Vec::new();
    if tools_expanded && !c.summary.is_empty() {
        segments.push(MarkdownSegment {
            text: c.summary.clone(),
            opts: RenderOpts {
                hyperlinks: styles.hyperlinks,
                default_emphasis: Emphasis::default(),
                syntax_highlight,
            },
            base_style: styles.text,
        });
    }
    MarkdownView::new(segments, leading, styles.markdown)
}

/// Header line for a compaction row: `Context compacted: 152k → 48k
/// tokens (freed 68%)`. `freed` is `0` when occupancy didn't drop (a
/// degenerate compaction), avoiding a misleading negative percentage.
/// A checkpoint stored without `tokens_after` reads `Context compacted:
/// 152k tokens before`.
#[allow(clippy::as_conversions)]
fn compaction_header(tokens_before: u64, tokens_after: Option<u64>) -> String {
    let Some(tokens_after) = tokens_after else {
        let before = format_tokens(tokens_before);
        return format!("Context compacted: {before} tokens before");
    };
    let freed = if tokens_before > tokens_after && tokens_before > 0 {
        ((tokens_before - tokens_after) as f64 / tokens_before as f64 * 100.0).round() as u64
    } else {
        0
    };
    format!(
        "Context compacted: {} → {} tokens (freed {freed}%)",
        format_tokens(tokens_before),
        format_tokens(tokens_after),
    )
}

/// A position inside one transcript entry, in the entry's own rendered-row
/// space at the current chat width: `line` is the wrapped-row index within the
/// entry and `col` is the display column (cell index) in that row, where
/// `col == width` means end-of-line. Ordering is document order: `EntryId` is
/// minted monotonically, so the derived tuple order (entry, line, col) sorts
/// positions the way they read top-to-bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SelPos {
    entry: EntryId,
    line: usize,
    col: usize,
}

/// A free-form transcript selection: an anchor and a caret, each an
/// entry-relative [`SelPos`]. Anchoring to `(entry, position)` rather than an
/// absolute viewport row means the highlight tracks its content across
/// scrolling and follow-tail. A zero-width selection
/// (`anchor == caret`) is a plain click with nothing highlighted.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Selection {
    anchor: SelPos,
    caret: SelPos,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectionUnit {
    Character,
    Word,
    Line,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WordClass {
    Whitespace,
    Delimiter,
    Regular,
}

#[derive(Clone, Copy)]
struct LastClick {
    at: Instant,
    pos: SelPos,
    count: u8,
}

/// The `(entry, line)` a screen row displays, produced by the per-frame walk
/// over realized entries. Used by the highlight to decide, per visible row,
/// which cells the selection covers.
#[derive(Clone, Copy)]
struct RowPos {
    entry: EntryId,
    line: usize,
}

/// Where the viewport should come to rest relative to the focused message
/// once a focus-navigation scroll finishes. Recorded when the scroll starts
/// so the final frame can land on the exact position the snap computes,
/// correcting any drift the estimate-based travel accrued.
///
/// `Top` and `Bottom` keep a margin of context on the side we scrolled from
/// (see [`focus_margin`]), so a stepped-to message never sits flush against a
/// viewport edge that has room to spare.
#[derive(Clone, Copy)]
enum FocusAnchor {
    /// The message's top sits `margin` rows below the viewport top (stepping
    /// to an older message, or hugging the top). `margin` is 0 for a message
    /// taller than the viewport, which is pinned to the top so its head shows.
    /// Otherwise it is what the content above allows, and the snap fits it to
    /// the viewport once the message is measured.
    Top { margin: u16 },
    /// The message's bottom sits `margin` rows above the viewport bottom
    /// (stepping to a newer message below the fold, or hugging the bottom).
    /// `margin` is what the content below allows, fitted like `Top`'s.
    Bottom { margin: u16 },
    /// The message is already framed with context on both sides. The snap only
    /// keeps it in view via `ensure_scroll`, it does not reframe.
    Keep,
}

/// How a [`ScrollAnim`] lands on its final frame.
#[derive(Clone, Copy)]
enum ScrollCompletion {
    /// Snap onto the focused message at the recorded anchor. Focus travel is
    /// estimate-based, so the snap corrects any residual drift.
    Focus(FocusAnchor),
    /// Apply the exact remaining line delta and stop. Page travel is an exact
    /// line count, and the glide also stops early once the viewport reaches the
    /// end it is heading for (see [`at_scroll_end`](TranscriptView::at_scroll_end)).
    Page,
}

/// An in-flight smooth scroll of the transcript viewport.
///
/// Both focus navigation and page scrolling move the viewport by a time-based
/// eased glide: [`total`](Self::total) lines over [`duration`](Self::duration),
/// driven by a self-scheduled tick chain. How the final frame lands depends on
/// [`completion`](Self::completion).
struct ScrollAnim {
    /// Signed line distance to travel: negative scrolls toward the top.
    total: f64,
    /// Lines already fed to the list this animation, so each tick applies only
    /// the incremental delta and per-frame rounding cannot drift.
    applied: f64,
    completion: ScrollCompletion,
    start: Instant,
    duration: Duration,
}

/// Interval between smooth-scroll frames, matching the drive loop's 60 fps cap.
const SCROLL_ANIM_FRAME_MS: u32 = 16;
/// Below this travel distance a focus step just snaps: a move of a line or two
/// is not worth animating and would only add latency.
const SCROLL_ANIM_MIN_LINES: f64 = 2.0;
/// Rows of context kept between a focus-stepped message and the viewport edge
/// it was scrolled toward, so the message never lands flush against the top or
/// bottom. Clamped away at the transcript ends, where there is nothing to show.
const FOCUS_SCROLL_MARGIN: u16 = 3;

/// Rows of context a focus step keeps on each side of entry `idx`:
/// [`FOCUS_SCROLL_MARGIN`], or half the rows the viewport has to spare beside
/// the entry when it cannot fit that on both sides.
///
/// Fitting the margin to both sides is what makes a resting frame stable. With
/// the full margin in a viewport too short for it, no frame satisfies both
/// sides, and focusing a message at rest moves it from one anchor to the other.
fn focus_margin(list: &ListView, idx: usize) -> u16 {
    let item_h = list
        .item_top_line(idx + 1)
        .saturating_sub(list.item_top_line(idx));
    let spare = u64::from(list.viewport_height().unwrap_or(0)).saturating_sub(item_h);
    u16::try_from(spare / 2).map_or(FOCUS_SCROLL_MARGIN, |half| half.min(FOCUS_SCROLL_MARGIN))
}

/// Terminal mouse reports do not carry the desktop's configured double-click
/// interval. Five hundred milliseconds matches the common desktop default.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const WORD_DELIMITERS: &str = "./\\()\"'-:,.;<>~!@#$%^&*|+=[]{}?│";
/// Per-line pacing for the glide, clamped to
/// [`SCROLL_ANIM_MIN_MS`]`..=`[`SCROLL_ANIM_MAX_MS`]. Roughly constant speed
/// for short and medium jumps, capped so a long jump stays snappy (the
/// ease-out then front-loads the distance and decelerates into the target).
const SCROLL_ANIM_MS_PER_LINE: f64 = 7.0;
const SCROLL_ANIM_MIN_MS: f64 = 60.0;
const SCROLL_ANIM_MAX_MS: f64 = 160.0;

/// Duration for a glide of `distance` lines (absolute).
#[allow(clippy::as_conversions)]
fn scroll_anim_duration(distance: f64) -> Duration {
    // `distance` is a line count and the product is clamped to a small
    // millisecond range, so the cast to `u64` never overflows or loses signal.
    let ms = (distance * SCROLL_ANIM_MS_PER_LINE).clamp(SCROLL_ANIM_MIN_MS, SCROLL_ANIM_MAX_MS);
    Duration::from_millis(ms as u64)
}

/// A line offset as `f64` for the smooth-scroll math. Transcript line counts
/// are far below the f64 integer-precision limit, so the cast is exact.
#[allow(clippy::as_conversions)]
fn line_as_f64(line: u64) -> f64 {
    line as f64
}

/// Round a signed line delta to `i32` for `ListView::scroll_lines`. The delta
/// is one frame's share of a bounded travel, so it never overflows.
#[allow(clippy::as_conversions)]
fn round_lines(v: f64) -> i32 {
    v.round() as i32
}

/// The chat area: a follow-tail `ListView` over the active transcript,
/// wrapped in [`ScrollBars`] for the vertical scrollbar thumb. The bar
/// reserves the rightmost column and hides its thumb while the transcript
/// fits the viewport.
///
/// The bars stamp both their own surface and the inner list's, so
/// content-area mouse events hit-test to the list and bar-column events
/// hit-test to the bars. This view is always an ancestor of both in the
/// hit list, so it observes those events in the capturing phase (wheel-up
/// disengages follow-tail, an active thumb drag is intercepted). It also
/// forwards mouse events to the bars from its own event handlers, which
/// [`observe_mouse`](Self::observe_mouse) explains stays correct and is not
/// double dispatch.
pub struct TranscriptView {
    chat: Rc<RefCell<ChatState>>,
    activity: Rc<RefCell<FocusedTranscript>>,
    activity_click: Option<GroupId>,
    activity_hit_rows: Vec<Option<GroupId>>,
    /// Folding is an explicit reading gesture, even when the expanded content
    /// still fits the viewport. Only a scroll toward the tail or a resume
    /// gesture may resume following newly arriving activity.
    activity_reading: bool,
    /// The chat list, shared with `bars`, which draws it and routes
    /// thumb drag-to-jump into it.
    list: Rc<RefCell<ListView>>,
    bars: Rc<RefCell<ScrollBars<ListView>>>,
    /// Memoized per-entry surfaces, shared into the [`EntryBuilder`]. See
    /// [`EntryRenderCache`]. Owned here so it survives across frames and so a
    /// theme swap or a global-toggle change can clear it.
    cache: Rc<RefCell<EntryRenderCache>>,
    /// The transcript's styles, shared into the [`EntryBuilder`]. Kept here so
    /// the per-entry text layout ([`entry_rows`](Self::entry_rows)) builds
    /// entries with the same styles the visible list does. Replaced by
    /// [`set_styles`](Self::set_styles) on a theme swap.
    styles: Rc<TranscriptStyles>,
    /// The per-session image store, shared with the [`EntryBuilder`] (which
    /// records pending images and reads transmitted ids) and the host loop
    /// (which transmits and frees). Held here so [`set_styles`](Self::set_styles)
    /// can rebuild the builder with the same handle on a theme swap.
    image_store: Rc<RefCell<ImageStore>>,
    /// The global display flags, owned by the shell and shared with every
    /// session's view. See [`TranscriptDisplay`].
    display: Rc<RefCell<TranscriptDisplay>>,
    /// Per-entry rendered rows, laid out on demand and cached. Select-to-copy
    /// extracts and highlights text out of these rather than a whole-transcript
    /// grid. See [`entry_rows`](Self::entry_rows).
    entry_text: EntryTextCache,
    /// `DrawContext` presentation state stashed from the last [`draw`], so the
    /// per-entry text layout builds under the same cell size and
    /// width-measurement method the visible render used and therefore wraps
    /// identically. The defaults are only a pre-first-draw fallback, and the
    /// layout is built on demand well after the first draw, so the stashed
    /// runtime values are what it actually uses.
    cell_size: Size,
    width_method: gwidth::Method,
    /// Last-seen view-wide render inputs. When any of these changes the
    /// whole cache is cleared, since they are not part of any per-entry
    /// fingerprint.
    last_globals: GlobalRenderInputs,
    /// The model incarnation the reading state belongs to.
    generation: u64,
    /// The shown agent and where its history started when this view last
    /// looked. A lower start for the same agent means a page of its earlier
    /// history was prepended.
    history_seen: (AgentId, u64),
    /// The shown view and the entry at the top of its viewport as last
    /// reconciled, so a prepend can put the viewport back on that entry.
    anchor: Option<(AgentId, EntryId)>,
    /// Set by Home while earlier history is unfetched: fetch all of it and
    /// keep the viewport at the top as it arrives.
    load_all_history: bool,
    /// Seek only until this message is in the loaded window.
    fork_message: Option<String>,
    /// Home just started loading the rest, and nobody has told the reader.
    history_announce: bool,
    /// A fetch failed. Nothing more is asked for until the user scrolls
    /// again, so a broken host is not asked in a loop.
    history_paused: bool,
    /// Keep an opening view behind a loading notice until the fetched history
    /// fills its viewport, ends, or fails. Later paging never hides the view.
    opening_history: bool,
    history_page_size: u64,
    history_layout: Option<HistoryLayout>,
    /// While true, every draw pins the viewport to the bottom so a
    /// streaming turn stays in view. Wheel-up and thumb drags
    /// disengage, a scroll that lands back at the bottom re-engages.
    /// Suspended while the transcript is focused: the item cursor then owns
    /// the viewport, so [`draw`](Widget::draw) neither pins the bottom nor
    /// re-engages while focus mode is active.
    follow_tail: bool,
    /// Whether the transcript is in focus mode, shared by `Rc` with the
    /// [`EntryBuilder`] (so the focus border tracks the mode) and the keymap
    /// host context (so the copy chord is gated on it). This
    /// view is the single writer: [`enter_focus_mode`](Self::enter_focus_mode)
    /// and [`exit_focus_mode`](Self::exit_focus_mode), driven by focus in/out,
    /// set it.
    focused: Rc<std::cell::Cell<bool>>,
    /// The armed-thread message id, shared by `Rc` with the [`EntryBuilder`]
    /// (so the thread border tracks the armed message) and the Shell (its
    /// single writer). Kept so [`set_styles`](Self::set_styles) can rebuild the
    /// builder on a theme swap without losing the handle.
    fork_armed: Rc<RefCell<Option<crate::fork::ThreadDraft>>>,
    /// Called when Esc exits transcript-focus mode to hand focus
    /// back to the editor. `None` until the host wires it in `Shell::new`.
    /// The resulting `FocusOut` clears the focus flag, exiting the mode.
    on_exit_focus: Option<Box<dyn FnMut(&mut EventContext)>>,
    /// Called after a plain click on a sub-agent box. The host routes the ID
    /// through the same observe path as the agent picker.
    on_observe_agent: Option<Box<dyn FnMut(AgentId)>>,
    /// A sub-agent box hit on the current left-button press. Cleared by any
    /// drag, so select-to-copy never switches views on release.
    agent_click: Option<AgentId>,
    /// Sub-agent boxes under each row of the last completed bounded draw.
    /// Mouse dispatch uses the previous frame, so hit testing must use its
    /// geometry rather than re-laying live entries between frames.
    agent_hit_rows: Vec<Option<AgentId>>,
    agent_hit_width: u16,
    /// The active free-form selection, if any. Set on a left-button press-drag
    /// over the content and kept highlighted after the release copies it,
    /// until the next plain click or Esc clears it.
    selection: Option<Selection>,
    /// The complete unit selected by the current press. A multi-click drag
    /// keeps this word or rendered line selected while extending by whole units.
    selection_origin: Option<Selection>,
    selection_unit: SelectionUnit,
    /// Recent press metadata used to derive double and triple clicks because
    /// terminal mouse protocols provide neither click counts nor timestamps.
    last_click: Option<LastClick>,
    /// The shell's toast stack, which a select-to-copy reports to directly.
    toasts: crate::toasts::ToastStack,
    /// Viewport size the last completed [`draw`](Widget::draw) laid out
    /// against. The mouse handlers run between draws with no `DrawContext`, so
    /// they read the geometry back from here to map widget-local coordinates
    /// into entry-relative selection positions. Zero before the first draw.
    last_view: Size,
    /// Weak self-reference, so scroll animations can schedule ticks targeting
    /// this widget to drive the smooth focus and page glides (see
    /// [`ScrollAnim`]). Set by the host via
    /// [`set_widget_ref`](Self::set_widget_ref) once the view is behind an
    /// `Rc`. Empty in unit tests, where ticks are never delivered, so a scroll
    /// there snaps rather than animating.
    me: Weak<RefCell<TranscriptView>>,
    /// The in-flight focus or page glide, if any. `None` when the viewport is
    /// at rest. Cleared to cancel a glide (e.g. when a snapping gesture
    /// supersedes it); see [`scroll_tick_scheduled`](Self::scroll_tick_scheduled).
    scroll_anim: Option<ScrollAnim>,
    /// Whether a scroll-animation tick is already pending. Keeps exactly one
    /// tick chain alive: cancelling [`scroll_anim`](Self::scroll_anim) leaves a
    /// pending tick to fire once and stop, and a glide started before that
    /// orphan fires reuses it rather than arming a second (double-speed) chain.
    scroll_tick_scheduled: bool,
}

const HISTORY_PAGE: u64 = 400;
const MAX_HISTORY_PAGE: u64 = 4000;

/// Only completed layouts can say whether a page added visible height.
struct HistoryLayout {
    position: (AgentId, u64),
    size: Size,
    padding: u16,
}

/// The view-wide render inputs the transcript cache does not fingerprint
/// per entry. A change to any of them invalidates every cached surface, so
/// [`TranscriptView::draw`] clears the cache wholesale on a change. These
/// toggles are rare, so a full clear costs one all-miss frame.
///
/// The display flags are shared by every session's view, but each view keeps
/// its own last-seen copy, so a view parked while a flag flipped clears its
/// cache on its first draw after it is shown again.
///
/// `show_image_in_terminal` rides here rather than the per-entry fingerprint
/// because that fingerprint folds only an image's transmitted id, absent for
/// both the disabled (text) and pending (blank reserve) states. Toggling the
/// setting flips an entry between those two id-less states, which the per-entry
/// fingerprint cannot see, so the wholesale clear is what makes images appear
/// and disappear without a stale replay.
#[derive(Clone, Copy, PartialEq, Eq)]
struct GlobalRenderInputs {
    active_view: AgentId,
    display: TranscriptDisplay,
}

impl GlobalRenderInputs {
    fn read(chat: &ChatState, display: TranscriptDisplay) -> GlobalRenderInputs {
        GlobalRenderInputs {
            active_view: chat.active_view(),
            display,
        }
    }
}

/// The first content column of a rendered entry row, past the shared chrome
/// indent every entry carries.
///
/// Selection is semantic: it never grabs the blank left margin the transcript
/// insets each entry by (`PADDING_X` columns). We skip at most that many
/// leading blank columns, so content-level leading whitespace past the margin
/// (a code block's indentation, say) is preserved, and a degenerate entry with
/// no margin keeps its first column. The blank test matches the tinted padding
/// a bubble paints as well as the default blank a plain entry leaves.
fn content_start(row: &[Cell]) -> usize {
    let blanks = row
        .iter()
        .take_while(|cell| cell.char.grapheme().trim().is_empty())
        .count();
    blanks.min(usize::from(PADDING_X))
}

fn content_end(row: &[Cell]) -> usize {
    row.iter()
        .rposition(|cell| {
            cell.selection_preserve_whitespace || !cell.char.grapheme().trim().is_empty()
        })
        .map_or_else(|| content_start(row), |i| i + 1)
}

fn word_class(grapheme: &str) -> WordClass {
    if grapheme.chars().all(char::is_whitespace) {
        WordClass::Whitespace
    } else if grapheme
        .chars()
        .next()
        .is_some_and(|ch| WORD_DELIMITERS.contains(ch))
    {
        WordClass::Delimiter
    } else {
        WordClass::Regular
    }
}

/// Expand a display-column range so neither endpoint splits a wide grapheme.
fn expand_to_graphemes(row: &[Cell], from: usize, to: usize) -> (usize, usize) {
    let mut expanded = (from.min(row.len()), to.min(row.len()));
    let mut col = 0;
    while col < row.len() {
        let next = col
            .saturating_add(usize::from(row[col].char.width.max(1)))
            .min(row.len());
        if col < expanded.1 && next > expanded.0 {
            expanded.0 = expanded.0.min(col);
            expanded.1 = expanded.1.max(next);
        }
        col = next;
    }
    expanded
}

/// Read a cell range once per grapheme, preserving selected whitespace while
/// dropping layout padding beyond the row's last content cell.
fn cell_range_text(row: &[Cell], from: usize, to: usize) -> String {
    let (from, to) = expand_to_graphemes(row, from, to.min(content_end(row)));
    let mut out = String::new();
    let mut col = from;
    while col < to {
        let cell = &row[col];
        if !cell.selection_excluded {
            out.push_str(cell.char.grapheme());
        }
        col = col.saturating_add(usize::from(cell.char.width.max(1)));
    }
    out
}

/// Read selected content from `lines`, restoring soft-wrap whitespace and
/// retaining logical line breaks. Decorative cells and rows do not contribute.
/// Backs [`TranscriptView::extract_selection`].
fn extract_from_lines(lines: &[Vec<Cell>], a: (usize, usize), b: (usize, usize)) -> String {
    // A selection's anchor and caret may be in either order; normalize to
    // min..=max in (row, col) lexicographic order (tuples compare that way).
    let (start, end) = if a <= b { (a, b) } else { (b, a) };
    if start == end {
        return String::new();
    }
    let (start_row, start_col) = start;
    let (end_row, end_col) = end;

    let mut out = String::new();
    let mut separator = None;
    for row in start_row..=end_row {
        // Rows only increase, so an out-of-range row means nothing more to read.
        let Some(cells) = lines.get(row) else {
            break;
        };
        if cells.iter().any(|cell| cell.selection_skip_row) {
            continue;
        }
        // The covered column span on this row: from `start_col` on the first
        // row, up to `end_col` on the last, whole otherwise. Clamped to the
        // row so an out-of-range column reads nothing rather than panicking.
        let from = if row == start_row { start_col } else { 0 };
        let to = if row == end_row { end_col } else { cells.len() };
        // Semantic selection: never read the chrome indent margin, so start at
        // the content column even when the range reaches into it.
        let from = from.max(content_start(cells));
        let from = from.min(cells.len());
        let to = to.min(cells.len()).max(from);
        if let Some(separator) = separator {
            out.push_str(separator);
        }
        out.push_str(&cell_range_text(cells, from, to));
        separator = Some(
            cells
                .iter()
                .find_map(|cell| cell.selection_continuation.as_deref())
                .unwrap_or("\n"),
        );
    }
    out
}

impl TranscriptView {
    /// Build the view over `chat`. `focused` is the transcript-focus flag,
    /// shared with the keymap host context so the copy chord and the focus
    /// border read the same state (this view is its single writer).
    /// `fork_armed` is the armed-thread message id, shared with the Shell
    /// (its single writer) so the thread border tracks the armed message.
    /// `image_store` is the per-session image store, shared with the host loop
    /// so the builder records pending images the host then transmits.
    /// `display` is the global display state, shared with the shell (its
    /// writer) and every other session's view.
    pub fn new(
        chat: Rc<RefCell<ChatState>>,
        theme: &Theme,
        focused: Rc<std::cell::Cell<bool>>,
        fork_armed: Rc<RefCell<Option<crate::fork::ThreadDraft>>>,
        toasts: crate::toasts::ToastStack,
        image_store: Rc<RefCell<ImageStore>>,
        display: Rc<RefCell<TranscriptDisplay>>,
    ) -> TranscriptView {
        // Caps are unknown at construction (the probe runs after `app.init`),
        // so build with the default (images off). `Shell::restyle` pushes
        // caps-aware styles once the probe lands. See [`TerminalCaps`].
        let styles = Rc::new(TranscriptStyles::from_theme(theme, TerminalCaps::default()));
        let cache = Rc::new(RefCell::new(EntryRenderCache::new()));
        let activity = Rc::new(RefCell::new(FocusedTranscript::default()));
        let builder = EntryBuilder {
            activity: Rc::clone(&activity),
            chat: Rc::clone(&chat),
            styles: Rc::clone(&styles),
            cache: Rc::clone(&cache),
            focus_mode: Rc::clone(&focused),
            fork_armed: Rc::clone(&fork_armed),
            copy_label: Rc::new(copy_label_spans(&styles)),
            fork_label: Rc::new(fork_label_spans(&styles)),
            image_store: Rc::clone(&image_store),
            display: Rc::clone(&display),
        };
        let mut list = ListView::new(Source::Builder(Box::new(builder)));
        // `draw_cursor` stays off in every mode: the focused-message marker is
        // the border painted into the bubble padding, not a cursor gutter. The
        // list cursor still exists and moves under focus navigation.
        // `draw_cursor` only controls the gutter drawing.
        list.draw_cursor = false;
        // Give the transcript a terminal-scrollback feel: when the content is
        // shorter than the chat slot it sits at the bottom, so the first message
        // lands right above the editor and later ones grow upward.
        list.anchor_short_to_bottom = true;
        let bars = ScrollBars::new(list);
        bars.borrow_mut().draw_horizontal_scrollbar = false;
        apply_scrollbar_thumbs(&mut bars.borrow_mut(), &styles);
        let list = Rc::clone(&bars.borrow().view);
        let last_globals = GlobalRenderInputs::read(&chat.borrow(), *display.borrow());
        let generation = chat.borrow().generation();
        TranscriptView {
            chat,
            activity,
            activity_click: None,
            activity_hit_rows: Vec::new(),
            activity_reading: false,
            list,
            bars,
            cache,
            styles,
            image_store,
            display,
            entry_text: EntryTextCache::new(),
            // Match the shell's `DrawContext` defaults so a layout built before
            // the first draw wraps the same way the first visible frame will.
            cell_size: Size {
                width: 10,
                height: 20,
            },
            width_method: gwidth::Method::Unicode,
            last_globals,
            generation,
            history_seen: (AgentId::Main, 1),
            anchor: None,
            load_all_history: false,
            fork_message: None,
            history_announce: false,
            history_paused: false,
            opening_history: true,
            history_page_size: HISTORY_PAGE,
            history_layout: None,
            follow_tail: true,
            focused,
            fork_armed,
            on_exit_focus: None,
            on_observe_agent: None,
            agent_click: None,
            agent_hit_rows: Vec::new(),
            agent_hit_width: 0,
            selection: None,
            selection_origin: None,
            selection_unit: SelectionUnit::Character,
            last_click: None,
            toasts,
            last_view: Size {
                width: 0,
                height: 0,
            },
            me: Weak::new(),
            scroll_anim: None,
            scroll_tick_scheduled: false,
        }
    }

    /// Stop motion and gestures and release reconstructible caches while keeping
    /// this session's reading position, follow-tail mode, and selection. Drawing
    /// the same model again restores layout without a presentation swap.
    pub(crate) fn suspend(&mut self) {
        self.cancel_scroll_anim();
        self.cancel_selection_gesture();
        // Cancellation never synthesizes a release that might copy text.
        self.bars
            .borrow_mut()
            .handle_event(&mut EventContext::new(), &Event::MouseCaptureLost);
        *self.cache.borrow_mut() = EntryRenderCache::new();
        self.entry_text = EntryTextCache::new();
        self.agent_hit_rows = Vec::new();
        self.agent_hit_width = 0;
        self.last_view = Size {
            width: 0,
            height: 0,
        };
        self.list.borrow_mut().suspend();
    }

    /// Re-engage follow-tail and discard reading state invalidated by a model
    /// rebuild or an active-agent view switch. Cache retirement independently
    /// prevents reuse of surfaces from another model generation.
    pub(crate) fn reset_to_tail(&mut self) {
        self.fork_message = None;
        self.cache.borrow_mut().clear();
        // Selection text is keyed by EntryId alone. Active-agent views reuse
        // those ids, and select-to-copy can run before the next draw.
        self.entry_text.clear();
        self.cancel_selection_gesture();
        self.agent_hit_rows.clear();
        self.activity_hit_rows.clear();
        self.activity.borrow_mut().selected = None;
        self.agent_hit_width = 0;
        let mut list = self.list.borrow_mut();
        list.suspend();
        list.cursor = 0;
        drop(list);
        self.follow_tail = true;
        self.opening_history = true;
        self.history_paused = false;
        self.history_page_size = HISTORY_PAGE;
        self.history_layout = None;
        self.activity_reading = false;
        self.selection = None;
        self.cancel_scroll_anim();
    }

    /// Discard reading and focus state from a replaced model. Returns whether
    /// the shell must return keyboard focus to the editor before dispatch.
    pub(crate) fn reconcile_model(&mut self) -> bool {
        let generation = self.chat.borrow().generation();
        if self.generation != generation {
            self.reset_to_tail();
            *self.activity.borrow_mut() = FocusedTranscript::default();
            self.focused.set(false);
            self.generation = generation;
            self.history_seen = self.history_now();
            self.anchor = None;
            self.load_all_history = false;
            return true;
        }
        self.reconcile_history();
        self.note_anchor();
        false
    }

    /// Remember which entry tops the viewport. Taken after every reconcile
    /// and every draw, the two places the scroll position settles.
    fn note_anchor(&mut self) {
        let view = self.chat.borrow().active_view();
        let top = usize::try_from(self.list.borrow().scroll_top()).ok();
        let top = top.and_then(|index| self.entry_id_at(index));
        self.anchor = top.map(|id| (view, id));
    }

    /// The shown agent and where its history starts in the model now.
    fn history_now(&self) -> (AgentId, u64) {
        let chat = self.chat.borrow();
        let view = chat.active_view();
        (view, chat.history_start(view))
    }

    /// Keep the viewport and cursor on their entries when a page of earlier
    /// history lands in front of them.
    fn reconcile_history(&mut self) {
        let now = self.history_now();
        if now == self.history_seen {
            return;
        }
        let same_view = now.0 == self.history_seen.0;
        let prepended = same_view && now.1 < self.history_seen.1;
        let home = self.load_all_history;
        self.history_seen = now;
        // Home loads the agent it was pressed on, not the next one shown.
        if now.1 <= 1 || !same_view {
            self.load_all_history = false;
        }
        if !prepended {
            return;
        }
        let moved = self.anchor.and_then(|(agent, top)| {
            let chat = self.chat.borrow();
            let entries = chat.transcript(agent)?.entries();
            let index = entries.binary_search_by_key(&top, |e| e.id).ok()?;
            let index = u32::try_from(index).ok()?;
            // A view the page added nothing to moves by zero.
            let moved = index.checked_sub(self.list.borrow().scroll_top())?;
            (agent == chat.active_view() && moved > 0).then_some(moved)
        });
        if let Some(moved) = moved {
            self.list.borrow_mut().items_prepended(moved);
            // Rows moved under any selection, which addresses them by position.
            self.cancel_selection_gesture();
            self.selection = None;
        }
        if home {
            self.list.borrow_mut().jump_to_item(0);
        }
    }

    /// How many entries of the shown agent's earlier history this view wants
    /// fetched now, `None` when it wants none: there is none, the viewport
    /// is not near the top of what is loaded, or a fetch failed and the
    /// reader has not scrolled since.
    pub(crate) fn history_wanted(&self) -> Option<u64> {
        /// Fetch when fewer entries than this remain above the viewport.
        const NEAR_TOP: u32 = 40;
        let now = self.history_now();
        // A page that landed but is not reconciled yet has not moved the
        // viewport, which would read as still near the top.
        if self.history_paused || now.1 <= 1 || now != self.history_seen {
            return None;
        }
        if self.load_all_history || self.fork_message.is_some() {
            return Some(MAX_HISTORY_PAGE);
        }
        let layout = self.history_layout.as_ref()?;
        if layout.position != now {
            return None;
        }
        let list = self.list.borrow();
        if list.viewport_height().is_none() {
            return None;
        }
        (list.scroll_top() < NEAR_TOP).then_some(self.history_page_size)
    }

    fn note_history_layout(&mut self, size: Size) {
        let layout = HistoryLayout {
            position: self.history_now(),
            size,
            padding: self.list.borrow().top_pad(),
        };
        if let Some(previous) = &self.history_layout {
            if previous.position.0 != layout.position.0 || previous.size != size {
                self.history_page_size = HISTORY_PAGE;
            } else if layout.position.1 < previous.position.1 {
                // A collapsed activity group can consume page after page
                // without filling another row. Grow bounded requests until
                // they reach something visible, then return to normal paging.
                self.history_page_size = if layout.padding > 0 && layout.padding >= previous.padding
                {
                    (self.history_page_size * 2).min(MAX_HISTORY_PAGE)
                } else {
                    HISTORY_PAGE
                };
            }
        }
        self.history_layout = Some(layout);
    }

    /// A cut before the first message opens at the beginning.
    pub(crate) fn seek_fork(&mut self, message: Option<String>) {
        self.reader_moved();
        self.cancel_scroll_anim();
        self.focused.set(false);
        self.follow_tail = false;
        self.fork_message = message;
        self.load_all_history = self.fork_message.is_none();
        if self.load_all_history {
            self.list.borrow_mut().jump_to_item(0);
        }
        self.history_announce = self.history_now().1 > 1;
    }

    fn land_fork_message(&mut self) {
        let Some(target) = &self.fork_message else {
            return;
        };
        let chat = self.chat.borrow();
        let index = chat.transcript(AgentId::Main).and_then(|t| {
            t.entries().iter().position(|e| match &e.kind {
                EntryKind::User(u) => u.message_id.as_ref() == Some(target),
                EntryKind::Assistant(a) => a.message_id.as_ref() == Some(target),
                _ => false,
            })
        });
        if index.is_some() || chat.history_start(AgentId::Main) <= 1 {
            self.fork_message = None;
            self.history_announce = false;
            let mut list = self.list.borrow_mut();
            list.item_count =
                Some(u32::try_from(self.entry_count()).expect("entry count fits u32"));
            list.jump_to_item(u32::try_from(index.unwrap_or(0)).expect("entry index fits u32"));
        }
    }

    /// The reader scrolled by a gesture other than Home: a paused fetch may
    /// resume, and a Home load stops pulling the viewport to the top.
    fn reader_moved(&mut self) {
        self.fork_message = None;
        self.history_paused = false;
        self.load_all_history = false;
        self.opening_history = false;
        self.history_page_size = HISTORY_PAGE;
    }

    /// Whether Home started loading the rest of the history since the last
    /// call, so the caller can say so once.
    pub(crate) fn take_history_announce(&mut self) -> bool {
        std::mem::take(&mut self.history_announce)
    }

    /// A history fetch failed: ask for nothing more until the reader scrolls.
    pub(crate) fn pause_history(&mut self) {
        self.fork_message = None;
        self.history_paused = true;
        self.load_all_history = false;
        self.opening_history = false;
    }

    /// Install the callback invoked when Esc leaves transcript-focus mode.
    /// The host wires it to move focus back to the editor (see `Shell::new`),
    /// whose `FocusOut` then clears the item cursor and exits the mode.
    pub(crate) fn set_on_exit_focus(&mut self, on_exit: Box<dyn FnMut(&mut EventContext)>) {
        self.on_exit_focus = Some(on_exit);
    }

    /// Install the callback invoked after a plain click on a sub-agent box.
    pub(crate) fn set_on_observe_agent(&mut self, on_observe: Box<dyn FnMut(AgentId)>) {
        self.on_observe_agent = Some(on_observe);
    }

    /// Cancel any in-flight sub-agent box click.
    pub(crate) fn cancel_agent_click(&mut self) {
        self.cancel_selection_gesture();
    }

    fn cancel_selection_gesture(&mut self) {
        self.agent_click = None;
        self.activity_click = None;
        self.selection_origin = None;
        self.selection_unit = SelectionUnit::Character;
        self.last_click = None;
    }

    /// Record the view's own `WidgetRef` (as a `Weak`), so focus navigation can
    /// schedule ticks targeting this widget to drive the smooth scroll. The
    /// host calls this once the view is behind an `Rc`. Without it a focus step
    /// snaps rather than animating.
    pub(crate) fn set_widget_ref(&mut self, me: Weak<RefCell<TranscriptView>>) {
        self.me = me;
    }

    /// This view's `WidgetRef`, for self-scheduled ticks. `None` when the weak
    /// self-reference is unset (unit tests) or has been dropped.
    fn widget(&self) -> Option<WidgetRef> {
        self.me.upgrade().map(|rc| -> WidgetRef { rc })
    }

    /// Entry count of the active view's transcript, or 0 when it has none.
    fn entry_count(&self) -> usize {
        let chat = self.chat.borrow();
        chat.transcript(chat.active_view())
            .map(|t| t.entries().len())
            .unwrap_or(0)
    }

    /// Whether the transcript is in focus mode. The mode lives on the shared
    /// [`focused`](Self::focused) flag, set by `FocusIn`/`FocusOut`.
    pub(crate) fn in_focus_mode(&self) -> bool {
        self.focused.get()
    }

    #[cfg(test)]
    pub(crate) fn is_at_bottom(&self) -> bool {
        self.list.borrow().is_at_bottom()
    }

    #[cfg(test)]
    pub(crate) fn is_following_tail(&self) -> bool {
        self.follow_tail
    }

    #[cfg(test)]
    pub(crate) fn has_selection(&self) -> bool {
        self.selection.is_some()
    }

    /// The entry indices of the active view's user messages, ascending
    /// (document order). Transcript-focus navigation steps between these,
    /// skipping assistant, tool, and other entries.
    fn user_message_indices(&self) -> Vec<usize> {
        let chat = self.chat.borrow();
        let Some(transcript) = chat.transcript(chat.active_view()) else {
            return Vec::new();
        };
        transcript
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry.kind, EntryKind::User(_)))
            .map(|(idx, _)| idx)
            .collect()
    }

    /// Whether the active view has at least one user message. Guards the
    /// enter-focus chord: with none there is nothing to step to.
    pub(crate) fn has_user_message(&self) -> bool {
        !self.user_message_indices().is_empty()
    }

    /// Move the item cursor onto entry `idx` and bring it into view, gliding
    /// the viewport there rather than snapping (see [`ScrollAnim`]). The
    /// destination keeps [`FOCUS_SCROLL_MARGIN`] rows of context on the side
    /// scrolled from (see [`FocusAnchor`]), so the surrounding replies stay on
    /// screen and the message never sits flush against a viewport edge.
    /// `idx` must be a valid entry index. `item_count` is refreshed first so
    /// the move sees the current length even before the focused view's first
    /// draw.
    fn focus_item(&mut self, ctx: &mut EventContext, idx: usize) {
        self.activity.borrow_mut().selected = None;
        let count = self.entry_count();
        {
            let mut list = self.list.borrow_mut();
            list.item_count = Some(u32::try_from(count).expect("entry count fits u32"));
            // Move the cursor at once so the focus border lands on the target
            // immediately; only the viewport lags behind and animates.
            list.cursor = u32::try_from(idx).expect("index fits u32");
        }
        self.start_focus_scroll(ctx, idx);
    }

    /// Plan and begin the glide toward the (already-cursored) entry `idx`.
    ///
    /// Reads the current viewport top and the target's extent from the list's
    /// geometry to decide where the viewport should rest ([`FocusAnchor`]) and
    /// how far it must travel. A travel below [`SCROLL_ANIM_MIN_LINES`], a
    /// viewport not yet measured, or a missing self-reference (unit tests) all
    /// land immediately instead of animating.
    fn start_focus_scroll(&mut self, ctx: &mut EventContext, idx: usize) {
        let count = self.entry_count();
        let (anchor, total) = {
            let list = self.list.borrow();
            let vh = f64::from(list.viewport_height().unwrap_or(0));
            let top0 = usize::try_from(list.scroll_top()).expect("top fits usize");
            let off0 = f64::from(list.scroll_offset());
            // Absolute line of the current viewport top and the target's top /
            // bottom, all from the same estimate-based read-model.
            let l0 = line_as_f64(list.item_top_line(top0)) + off0;
            let target_top = line_as_f64(list.item_top_line(idx));
            let target_bottom = line_as_f64(list.item_top_line(idx + 1));
            let item_h = target_bottom - target_top;

            // The margin is fitted to the viewport (see [`focus_margin`]), and
            // the same value decides below whether the message is already
            // framed, so a frame this plan rests on is one it keeps.
            let fitted = focus_margin(&list, idx);
            let margin = f64::from(fitted);

            // Cap the margin by the content on that side, so a message at the
            // transcript's start or end hugs the edge rather than baring a
            // strip of blank rows nothing can fill.
            let above = list.item_top_line(idx);
            let below = list
                .item_top_line(count)
                .saturating_sub(list.item_top_line(idx + 1));
            let cap = |rows: u64| -> u16 {
                u16::try_from(u64::from(FOCUS_SCROLL_MARGIN).min(rows))
                    .unwrap_or(FOCUS_SCROLL_MARGIN)
            };
            let top_margin = cap(above);
            let bottom_margin = cap(below);

            // Choose the resting frame, keeping the (capped) margin of context
            // on the side we scrolled from. A message as tall as the viewport
            // or taller is pinned to the top so its head shows. An older
            // target (or one hugging the top) rests below the top; a newer one
            // below the fold (or hugging the bottom) rests above the bottom; an
            // already-framed one does not move.
            let (anchor, ldest) = if item_h >= vh {
                (FocusAnchor::Top { margin: 0 }, target_top)
            } else if idx <= top0 || target_top - margin < l0 {
                (
                    FocusAnchor::Top { margin: top_margin },
                    target_top - f64::from(top_margin.min(fitted)),
                )
            } else if target_bottom + margin > l0 + vh {
                (
                    FocusAnchor::Bottom {
                        margin: bottom_margin,
                    },
                    target_bottom + f64::from(bottom_margin.min(fitted)) - vh,
                )
            } else {
                (FocusAnchor::Keep, l0)
            };
            (anchor, ldest - l0)
        };

        let viewport_unmeasured = self.list.borrow().viewport_height().is_none();
        if viewport_unmeasured || self.widget().is_none() || total.abs() < SCROLL_ANIM_MIN_LINES {
            // Nothing to animate: land now and drop any in-flight glide so it
            // cannot keep driving the viewport past this destination.
            self.scroll_anim = None;
            self.snap_focus(anchor);
            return;
        }
        self.scroll_anim = Some(ScrollAnim {
            total,
            applied: 0.0,
            completion: ScrollCompletion::Focus(anchor),
            start: Instant::now(),
            duration: scroll_anim_duration(total.abs()),
        });
        self.schedule_scroll_tick(ctx);
        ctx.redraw = true;
    }

    /// Begin a page glide of `delta` lines (negative scrolls up), the smooth
    /// counterpart to [`ListView::scroll_lines`]. A missing self-reference
    /// (unit tests) or an unmeasured viewport applies the delta at once, and a
    /// glide already at the edge it heads for is a no-op.
    ///
    /// A press during an in-flight page glide carries that glide's unfinished
    /// travel into the new one, so rapid presses reach the same cumulative
    /// position repeated instant scrolls would rather than restarting from
    /// mid-glide and under-scrolling.
    fn start_line_scroll(&mut self, ctx: &mut EventContext, delta: i32) {
        if self.widget().is_none() || self.list.borrow().viewport_height().is_none() {
            self.scroll_anim = None;
            self.list.borrow_mut().scroll_lines(delta);
            return;
        }
        // Carry an in-flight page glide's remaining travel. A focus glide's
        // travel is measured against a cursor, not the viewport top, so it is
        // discarded (the new page glide replaces it outright).
        let carried = match &self.scroll_anim {
            Some(a) if matches!(a.completion, ScrollCompletion::Page) => a.total - a.applied,
            _ => 0.0,
        };
        let total = f64::from(delta) + carried;
        if self.at_scroll_end(total < 0.0) {
            self.scroll_anim = None;
            return;
        }
        if total.abs() < SCROLL_ANIM_MIN_LINES {
            // A net move too small to bother animating (e.g. a reversal that
            // nearly cancels the carry): apply it at once and drop the glide.
            self.scroll_anim = None;
            self.list.borrow_mut().scroll_lines(round_lines(total));
            return;
        }
        self.scroll_anim = Some(ScrollAnim {
            total,
            applied: 0.0,
            completion: ScrollCompletion::Page,
            start: Instant::now(),
            duration: scroll_anim_duration(total.abs()),
        });
        self.schedule_scroll_tick(ctx);
        ctx.redraw = true;
    }

    /// Schedule the next scroll-animation frame unless one is already pending.
    /// The [`scroll_tick_scheduled`](Self::scroll_tick_scheduled) guard keeps
    /// exactly one tick chain alive across cancellation and retarget.
    fn schedule_scroll_tick(&mut self, ctx: &mut EventContext) {
        if self.scroll_tick_scheduled {
            return;
        }
        if let Some(widget) = self.widget() {
            ctx.tick(SCROLL_ANIM_FRAME_MS, widget);
            self.scroll_tick_scheduled = true;
        }
    }

    /// Cancel any in-flight glide so a manual or instant scroll owns the
    /// viewport. Any already-scheduled tick fires once, finds no animation, and
    /// stops (see [`scroll_tick_scheduled`](Self::scroll_tick_scheduled)), so
    /// this need not touch the tick flag.
    fn cancel_scroll_anim(&mut self) {
        self.scroll_anim = None;
    }

    /// Whether the viewport, as of the last draw, has reached the edge it would
    /// head for scrolling `toward_top` (or downward when false). A page glide
    /// stops here rather than spending its duration re-applying deltas the draw
    /// clamps away at the edge.
    fn at_scroll_end(&self, toward_top: bool) -> bool {
        let list = self.list.borrow();
        if toward_top {
            list.scroll_top() == 0 && list.scroll_offset() == 0
        } else {
            list.is_at_bottom()
        }
    }

    /// Land the viewport on the focused message at once, at the position the
    /// glide targets.
    ///
    /// `Top` and `Bottom` both pin the message a fixed number of rows down from
    /// the viewport top and back-fill the preceding entries above it, so the
    /// resting frame is exact regardless of the estimate the glide travelled
    /// on. `Keep` only ensures the message stays in view without reframing.
    fn snap_focus(&self, anchor: FocusAnchor) {
        let mut list = self.list.borrow_mut();
        let cursor = list.cursor;
        if let FocusAnchor::Keep = anchor {
            list.ensure_scroll();
            return;
        }
        // Recompute the message height from the now-measured layout so the
        // landing is exact regardless of the estimate the glide travelled on.
        let idx = usize::try_from(cursor).expect("cursor fits usize");
        let vh = i32::from(list.viewport_height().unwrap_or(0));
        let item_h = i32::try_from(
            list.item_top_line(idx + 1)
                .saturating_sub(list.item_top_line(idx)),
        )
        .unwrap_or(vh);
        // Rows of the preceding entries to reveal above the message. The
        // margin is refitted to the measured height, so the frame is the one
        // the plan keeps when it next reads this layout, and the message lands
        // fully in view unless it is taller than the viewport.
        let fitted = focus_margin(&list, idx);
        let rows_above = match anchor {
            FocusAnchor::Top { margin } => i32::from(margin.min(fitted)),
            FocusAnchor::Bottom { margin } => vh - i32::from(margin.min(fitted)) - item_h,
            FocusAnchor::Keep => unreachable!("handled above"),
        };
        list.jump_to_item(cursor);
        if rows_above > 0 {
            // The draw clamps at the transcript top when there are fewer rows
            // above, so a message near the start simply gets less context.
            list.scroll_lines(-rows_above);
        }
    }

    /// Advance the in-flight glide one frame, re-arming until it finishes.
    /// Driven by `Event::Tick`. A no-op with no animation.
    ///
    /// Each frame applies only the incremental eased delta so per-frame
    /// rounding cannot drift. A focus glide finishes by snapping to its anchor
    /// (its estimate-based deltas need not have landed exactly); a page glide
    /// applies the exact remainder, and also stops early the moment the
    /// viewport reaches the edge it heads for.
    fn advance_scroll_anim(&mut self, ctx: &mut EventContext) {
        self.advance_scroll_anim_at(ctx, Instant::now());
    }

    /// Clock-controlled implementation used by deterministic animation tests.
    /// Production ticks pass [`Instant::now`] through the wrapper above.
    fn advance_scroll_anim_at(&mut self, ctx: &mut EventContext, now: Instant) {
        // This delivery consumes the pending tick; a continuing glide re-arms
        // below via `schedule_scroll_tick`.
        self.scroll_tick_scheduled = false;
        let Some(mut anim) = self.scroll_anim.take() else {
            return;
        };
        // A page glide that has reached its edge cannot move further, so drop
        // it rather than tick out the rest of its duration.
        if matches!(anim.completion, ScrollCompletion::Page) && self.at_scroll_end(anim.total < 0.0)
        {
            return;
        }
        let elapsed = now.saturating_duration_since(anim.start);
        let t = (elapsed.as_secs_f64() / anim.duration.as_secs_f64()).clamp(0.0, 1.0);
        if t >= 1.0 {
            match anim.completion {
                ScrollCompletion::Focus(anchor) => self.snap_focus(anchor),
                ScrollCompletion::Page => {
                    let delta = anim.total - anim.applied;
                    if delta.abs() >= 1.0 {
                        self.list.borrow_mut().scroll_lines(round_lines(delta));
                    }
                }
            }
            ctx.redraw = true;
            return;
        }
        // Ease-out cubic: fast to start, decelerating into the target.
        let eased = 1.0 - (1.0 - t).powi(3);
        let want = (anim.total * eased).round();
        let delta = want - anim.applied;
        if delta != 0.0 {
            self.list.borrow_mut().scroll_lines(round_lines(delta));
        }
        anim.applied = want;
        self.scroll_anim = Some(anim);
        self.schedule_scroll_tick(ctx);
        ctx.redraw = true;
    }

    /// Move the cursor onto the newest (last) user message. Used on entering
    /// focus mode and for the End / G jump. A no-op with no user message.
    fn focus_last_user_message(&mut self, ctx: &mut EventContext) {
        if let Some(&idx) = self.user_message_indices().last() {
            self.focus_item(ctx, idx);
        }
    }

    /// Move the cursor onto the oldest (first) user message. Home / g jump.
    /// A no-op with no user message.
    fn focus_first_user_message(&mut self, ctx: &mut EventContext) {
        if let Some(&idx) = self.user_message_indices().first() {
            self.focus_item(ctx, idx);
        }
    }

    /// Step to the next-older user message (toward index 0 from the current
    /// cursor). Clamps at the first, so a no-op once there is none older. It
    /// finds the nearest user message strictly above the cursor, which is
    /// defensive against a cursor that ever sits on a non-user entry.
    pub(crate) fn focus_prev_user_message(&mut self, ctx: &mut EventContext) {
        let cursor = usize::try_from(self.list.borrow().cursor).expect("cursor fits usize");
        if let Some(&idx) = self
            .user_message_indices()
            .iter()
            .rev()
            .find(|&&i| i < cursor)
        {
            self.focus_item(ctx, idx);
        }
    }

    /// Step to the next-newer user message (toward the end). Clamps at the
    /// last, so a no-op once there is none newer. It finds the nearest user
    /// message strictly below the cursor, defensive the same way
    /// [`focus_prev_user_message`](Self::focus_prev_user_message) is.
    fn focus_next_user_message(&mut self, ctx: &mut EventContext) {
        let cursor = usize::try_from(self.list.borrow().cursor).expect("cursor fits usize");
        if let Some(&idx) = self.user_message_indices().iter().find(|&&i| i > cursor) {
            self.focus_item(ctx, idx);
        }
    }

    /// The text of the focused user message, for the copy chord. `None` before
    /// the transcript is shown, outside focus mode, or off a user message.
    ///
    /// Returns the message's own content (`joined_text`), which is the whole
    /// message the copy action promises, not the rendered cells (that would
    /// carry the border glyphs and padding).
    pub(crate) fn focused_message_text(&self) -> Option<String> {
        if !self.in_focus_mode() || self.last_view.height == 0 {
            return None;
        }
        let idx = usize::try_from(self.list.borrow().cursor).ok()?;
        let chat = self.chat.borrow();
        let entry = chat.transcript(chat.active_view())?.entries().get(idx)?;
        match &entry.kind {
            EntryKind::User(user) => Some(user.joined_text()),
            _ => None,
        }
    }

    /// The focused user message's thread draft and editor text for the `b` shortcut.
    ///
    /// `Some` only when the transcript is shown in focus mode, the cursor sits
    /// on an `EntryKind::User` entry, and the active view is Main. A sub-agent user message is not a
    /// fork point: its parent chain lives on a sub thread, so anchoring the
    /// user thread head there would splice the user thread onto a
    /// sub-agent thread. We gate the Main-view check here (rather than in the
    /// caller) because `chat.active_view()` is already in hand.
    pub(crate) fn focused_thread(&self) -> Option<(crate::fork::ThreadDraft, String)> {
        if !self.in_focus_mode() || self.last_view.height == 0 {
            return None;
        }
        let chat = self.chat.borrow();
        if chat.active_view() != AgentId::Main {
            return None;
        }
        let idx = usize::try_from(self.list.borrow().cursor).ok()?;
        let entry = chat.transcript(chat.active_view())?.entries().get(idx)?;
        match &entry.kind {
            // A user row with no durable id (nothing in the TUI produces
            // one, but the type allows it) is not a thread anchor: there
            // is no log entry to fork from.
            EntryKind::User(user) => Some((
                crate::fork::ThreadDraft::new(
                    aj_wire::ForkPoint::Before(user.message_id.clone()?),
                    user.recorded_settings.clone(),
                ),
                user.joined_text(),
            )),
            _ => None,
        }
    }

    /// Enter transcript-focus mode: set the shared focus flag, suspend
    /// follow-tail so the cursor is not fought by auto-scroll, and land the
    /// cursor on the newest user message. Driven by `Event::FocusIn`, so the
    /// mode is exactly "the transcript is the focused widget".
    fn enter_focus_mode(&mut self, ctx: &mut EventContext) {
        // The focus flag drives the per-entry border (via the shared cell the
        // `EntryBuilder` reads) that marks the focused message. `draw_cursor`
        // stays off.
        self.focused.set(true);
        self.follow_tail = false;
        self.focus_last_user_message(ctx);
        ctx.redraw = true;
    }

    /// Leave transcript-focus mode: clear the shared focus flag. Driven by
    /// `Event::FocusOut`, so it also fires when an opening overlay steals focus
    /// (the overlay's `request_focus` sends this a `FocusOut`).
    fn exit_focus_mode(&self, ctx: &mut EventContext) {
        self.focused.set(false);
        self.activity.borrow_mut().selected = None;
        ctx.redraw = true;
    }

    /// Handle a key press while the transcript is focused, stepping the item
    /// cursor between user messages. A no-op when not focused (the key then
    /// falls through unconsumed).
    ///
    /// Tab is not handled here: the global capture-phase chord owns it and
    /// dispatches to [`focus_prev_user_message`](Self::focus_prev_user_message).
    /// PageUp/PageDown and Home/End are likewise globally-bound capture-phase
    /// chords, consumed ahead of the focused transcript and dispatched to the
    /// mode-aware [`scroll_to_top`](Self::scroll_to_top) /
    /// [`scroll_to_bottom`](Self::scroll_to_bottom).
    fn handle_focus_key(&mut self, ctx: &mut EventContext, key: &Key) {
        if !self.in_focus_mode() {
            return;
        }
        let empty = Modifiers::empty();
        if self.display.borrow().transcript_mode == aj_conf::TranscriptMode::Focused {
            if key.matches(u32::from('['), empty) || key.matches(u32::from(']'), empty) {
                let cursor = usize::try_from(self.list.borrow().cursor).unwrap_or(0);
                let next = self
                    .activity
                    .borrow_mut()
                    .navigate(cursor, key.matches(u32::from(']'), empty));
                if let Some((index, entry)) = next {
                    self.reveal_activity(index, entry);
                }
                return ctx.consume_and_redraw();
            }
            if key.matches(Key::ENTER, empty) {
                let selected = self.activity.borrow().selected;
                if let Some(id) = selected {
                    self.toggle_activity(id);
                    let index = usize::try_from(self.list.borrow().cursor).unwrap_or(0);
                    if let Some(entry) = self.entry_id_at(index) {
                        self.reveal_activity(index, entry);
                    }
                    return ctx.consume_and_redraw();
                }
            }
        }
        let ctrl = Modifiers::CTRL;
        if key.matches(Key::UP, empty)
            || key.matches(u32::from('k'), empty)
            || key.matches(u32::from('p'), ctrl)
        {
            self.focus_prev_user_message(ctx);
            ctx.consume_and_redraw();
        } else if key.matches(Key::DOWN, empty)
            || key.matches(u32::from('j'), empty)
            || key.matches(u32::from('n'), ctrl)
            || key.matches(Key::TAB, Modifiers::SHIFT)
        {
            self.focus_next_user_message(ctx);
            ctx.consume_and_redraw();
        } else if key.matches(u32::from('g'), empty) {
            self.focus_first_user_message(ctx);
            ctx.consume_and_redraw();
        } else if key.matches(u32::from('g'), Modifiers::SHIFT) {
            self.focus_last_user_message(ctx);
            ctx.consume_and_redraw();
        } else if key.matches(Key::ESCAPE, empty) {
            // Leave focus at the live bottom: a clean resting position to hand
            // back to the editor. Re-engage follow-tail so the next draw (out
            // of focus mode by then, via the `FocusOut` the exit callback
            // triggers) pins the viewport there, and drop any in-flight glide
            // so it cannot fight the re-pin. Gated on having an exit callback:
            // without one there is no `FocusOut` to leave the mode, so we must
            // not strand `follow_tail` on inside focus mode. This lands the
            // exit at the bottom only for Esc: an overlay stealing focus exits
            // through `exit_focus_mode` alone and leaves the scroll where it was.
            if self.on_exit_focus.is_some() {
                self.resume_follow_tail();
            }
            if let Some(on_exit) = self.on_exit_focus.as_mut() {
                on_exit(ctx);
            }
            ctx.consume_and_redraw();
        }
    }

    /// Scroll the transcript up by half a viewport (the PageUp chord).
    ///
    /// A manual scroll up means the reader wants history, so follow-tail
    /// disengages and new content stops yanking the viewport to the bottom.
    /// (Paging up on a transcript that fits the viewport can't move it, so
    /// the draw re-engages follow-tail right away, leaving it pinned.)
    pub(crate) fn page_up(&mut self, ctx: &mut EventContext) {
        self.reader_moved();
        self.follow_tail = false;
        // Read the viewport under a short immutable borrow that drops at the
        // end of the statement, before `start_line_scroll` borrows again.
        let lines = crate::scroll::half_page_scroll_lines(self.list.borrow().viewport_height());
        self.start_line_scroll(ctx, -lines);
    }

    /// Scroll the transcript down by half a viewport (the PageDown chord).
    ///
    /// This never touches `follow_tail` directly. If the glide lands back at
    /// the bottom the next draw re-engages follow-tail (see
    /// [`draw`](Widget::draw)), so paging down to the end resumes following
    /// streamed content.
    pub(crate) fn page_down(&mut self, ctx: &mut EventContext) {
        self.reader_moved();
        self.activity_reading = false;
        let lines = crate::scroll::half_page_scroll_lines(self.list.borrow().viewport_height());
        self.start_line_scroll(ctx, lines);
    }

    /// Scroll the transcript to the top (Home), mode-aware.
    pub(crate) fn scroll_to_top(&mut self, ctx: &mut EventContext) {
        self.fork_message = None;
        if self.in_focus_mode() {
            // Focus mode: move the item cursor onto the first user message,
            // matching the `g` jump.
            self.focus_first_user_message(ctx);
            return;
        }
        // Reaching the top means the reader left the tail, so follow-tail
        // disengages. `jump_to_item(0)` pins the scroll window to item 0 at
        // offset 0, the very first line, rather than only moving the hidden
        // cursor. Cancel any in-flight glide so it cannot drive the viewport
        // back off the top afterward.
        self.cancel_scroll_anim();
        self.follow_tail = false;
        self.list.borrow_mut().jump_to_item(0);
        // The top of what is loaded is not the top of the session while
        // earlier history is unfetched. Fetch it all and stay at the top.
        self.history_paused = false;
        let earlier = self.history_now().1 > 1;
        self.history_announce = earlier && !self.load_all_history;
        self.load_all_history = earlier;
    }

    /// Scroll the transcript to the bottom (End), mode-aware.
    pub(crate) fn scroll_to_bottom(&mut self, ctx: &mut EventContext) {
        self.reader_moved();
        if self.in_focus_mode() {
            // Focus mode: move the item cursor onto the last user message,
            // matching the `G` jump.
            self.focus_last_user_message(ctx);
            return;
        }
        // Re-engaging follow-tail is the whole gesture: the next draw runs the
        // inner list's `scroll_to_bottom` and the transcript resumes following
        // the tail (see [`draw`](Widget::draw)). Cancel any in-flight glide so
        // it does not fight the re-pin.
        self.resume_follow_tail();
    }

    /// Handles Escape after focused widgets and overlays decline it.
    ///
    /// A live selection owns the first key. Otherwise, Escape resumes a
    /// detached viewport and leaves an already-following transcript unclaimed.
    pub(crate) fn handle_unfocused_escape(&mut self) -> bool {
        if self.in_focus_mode() {
            return false;
        }
        if self.selection.take().is_some() {
            return true;
        }
        if self.follow_tail {
            return false;
        }
        self.resume_follow_tail();
        true
    }

    /// Re-engages follow-tail so the next draw pins the transcript to the bottom.
    pub(crate) fn resume_follow_tail(&mut self) {
        self.cancel_scroll_anim();
        self.activity_reading = false;
        self.follow_tail = true;
    }

    /// Rebuild the transcript's styles from a fresh palette, for a
    /// runtime theme swap. Replaces the row builder (so the per-entry
    /// widgets, which are rebuilt every frame, pick up the new colors)
    /// and re-applies the scrollbar thumb tints. Scroll position is
    /// left untouched, so a reload doesn't jump the viewport.
    pub(crate) fn set_styles(&mut self, styles: Rc<TranscriptStyles>) {
        // A theme swap re-tints every entry, so every cached surface is stale.
        self.cache.borrow_mut().clear();
        // The per-entry text cache holds re-tinted cells too, so drop it.
        self.entry_text.clear();
        let builder = EntryBuilder {
            chat: Rc::clone(&self.chat),
            activity: Rc::clone(&self.activity),
            styles: Rc::clone(&styles),
            cache: Rc::clone(&self.cache),
            focus_mode: Rc::clone(&self.focused),
            fork_armed: Rc::clone(&self.fork_armed),
            copy_label: Rc::new(copy_label_spans(&styles)),
            fork_label: Rc::new(fork_label_spans(&styles)),
            image_store: Rc::clone(&self.image_store),
            display: Rc::clone(&self.display),
        };
        self.list.borrow_mut().children = Source::Builder(Box::new(builder));
        apply_scrollbar_thumbs(&mut self.bars.borrow_mut(), &styles);
        self.styles = styles;
    }
}

impl TranscriptView {
    /// The active view's entry `id` laid out at content width `width` into its
    /// rendered rows (cells), cached per entry and reused while the entry's
    /// fingerprint and width hold. An unknown id yields no rows.
    ///
    /// Wraps identically to the visible render because it builds the entry
    /// through the same [`build_entry_widget`] under the cell size and width
    /// method stashed from the last draw.
    fn entry_rows(&mut self, id: EntryId, width: u16) -> Rc<Vec<Vec<Cell>>> {
        // Resolve the live entry's fingerprint under a short borrow that we
        // drop before the hit check. The miss path below re-borrows and holds
        // the borrow across `widget.draw`, which is safe because the entry
        // widget captures no `chat` handle (the same rationale as the visible
        // `CachingEntry`).
        let (generation, fingerprint) = {
            let chat = self.chat.borrow();
            let agent = chat.active_view();
            match chat.transcript(agent).and_then(|t| t.get(id)) {
                Some(entry) => {
                    let mut hasher = DefaultHasher::new();
                    entry_fingerprint(entry, &chat).hash(&mut hasher);
                    self.activity.borrow().hash(entry.id, &mut hasher);
                    (chat.generation(), hasher.finish())
                }
                None => return Rc::new(Vec::new()),
            }
        };
        if let Some(rows) = self.entry_text.get(id, generation, fingerprint, width) {
            return rows;
        }
        // MISS: lay the entry out under the same per-entry constraints the
        // visible `ListView` draws each child under (min/max width `width`,
        // height unbounded so the entry yields all its rows) and the stashed
        // presentation state, so the rows wrap the way the render does.
        let ctx = DrawContext {
            min: Size { width, height: 0 },
            max: MaxSize {
                width: Some(width),
                height: None,
            },
            cell_size: self.cell_size,
            width_method: self.width_method,
        };
        let rows = {
            let chat = self.chat.borrow();
            let agent = chat.active_view();
            let Some(entry) = chat.transcript(agent).and_then(|t| t.get(id)) else {
                return Rc::new(Vec::new());
            };
            // `entry_rows` feeds the select-to-copy measurement, so an image
            // renders as its `[image: ...]` text (copying over an image yields
            // that text, not a blank reserve). Force `Disabled` here.
            let surface = self.activity.borrow_mut().draw(
                entry,
                &chat,
                *self.display.borrow(),
                &self.styles,
                None,
                ImageRender::Disabled,
                &ctx,
            );
            let mut rows = surface_rows(&surface);
            for row in &mut rows {
                // The list composites entries into a `width`-wide surface, so a
                // short row is padded and an over-wide one clipped there. Match
                // that so a coordinate lines up with the visible grid.
                row.resize(usize::from(width), Cell::default());
            }
            rows
        };
        let rows = Rc::new(rows);
        self.entry_text
            .insert(id, generation, fingerprint, width, Rc::clone(&rows));
        rows
    }

    /// Rendered-row count of entry `id` at `width`.
    ///
    /// Usually at least 1, but a hidden token-usage row (see
    /// [`build_entry_widget`]) renders zero rows. The per-entry walks must see
    /// that true zero, otherwise their row accounting drifts by one against the
    /// composited list for every entry below a hidden row.
    fn entry_height(&mut self, id: EntryId, width: u16) -> usize {
        self.entry_rows(id, width).len()
    }

    /// The `EntryId` at index `idx` of the active view's transcript, if any.
    /// Takes a short `self.chat` borrow, so a caller must not hold another one
    /// across the call (in particular, do not nest it with `entry_height`).
    fn entry_id_at(&self, idx: usize) -> Option<EntryId> {
        let chat = self.chat.borrow();
        chat.transcript(chat.active_view())?
            .entries()
            .get(idx)
            .map(|e| e.id)
    }

    /// The text covered by the selection at content width `width`, as
    /// `[start, end]` in [`SelPos`] order (either endpoint may come first).
    ///
    /// Walks the spanned entries, laying each out on demand, takes the covered
    /// row/col range out of each via [`extract_from_lines`], and joins entries
    /// with `\n`. Bounded by the selection length, not the transcript length.
    fn extract_selection(&mut self, width: u16, a: SelPos, b: SelPos) -> String {
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        if start == end {
            return String::new();
        }
        // Snapshot the spanned entry ids under a short borrow. `EntryId` order
        // is document order, so the span is a contiguous id range.
        let ids: Vec<EntryId> = {
            let chat = self.chat.borrow();
            let agent = chat.active_view();
            match chat.transcript(agent) {
                Some(t) => t
                    .entries()
                    .iter()
                    .filter(|e| e.id >= start.entry && e.id <= end.entry)
                    .map(|e| e.id)
                    .collect(),
                None => Vec::new(),
            }
        };
        let mut parts: Vec<String> = Vec::with_capacity(ids.len());
        for id in ids {
            let rows = self.entry_rows(id, width);
            // Folded activity has no rendered boundary to copy.
            if rows.is_empty() {
                continue;
            }
            // The start entry is read from the anchor position, the end entry
            // up to the caret position, and whole entries in between.
            let from_line = if id == start.entry { start.line } else { 0 };
            let from_col = if id == start.entry { start.col } else { 0 };
            let to_line = if id == end.entry {
                end.line
            } else {
                rows.len().saturating_sub(1)
            };
            let to_col = if id == end.entry {
                end.col
            } else {
                usize::from(width)
            };
            parts.push(extract_from_lines(
                &rows,
                (from_line, from_col),
                (to_line, to_col),
            ));
        }
        // An entry boundary is a newline, matching how the concatenated rows of
        // adjacent entries would join.
        parts.join("\n")
    }
}

impl TranscriptView {
    /// Mouse observation shared by both dispatch phases: an active
    /// thumb drag is handed to the bars (and disengages follow-tail
    /// when it moves the viewport), and any manual wheel-up means the
    /// user wants to read history, so new content must stop yanking
    /// the viewport to the bottom.
    fn observe_mouse(&mut self, ctx: &mut EventContext, event: &Event, m: &mouse::Mouse) {
        // NOTE: the bars self-stamp their surface, so the bus can reach them
        // directly, yet we still forward here on purpose. Forwarding lets the
        // transcript branch on the bars' consume result within the same event:
        // a thumb drag drops follow-tail and cancels the glide, and the content
        // selection below runs only when the bars declined, so grabbing the
        // thumb scrolls rather than selects. Relying on bus routing alone would
        // force us to infer the drag from state a prior event set, which is
        // subtler for no gain.
        //
        // This forward is not double dispatch. The transcript is an ancestor of
        // the bars in the hit path, so during a drag this capture-phase forward
        // consumes the event before the bus's capture walk descends to the
        // bars, and a thumb press is consumed at the bars target before the
        // bubble phase climbs back to the transcript. A motion neither consumes
        // reaches the bars' handlers twice, once via the bus and once here, but
        // those are idempotent (hover only tracks position, capture is inert
        // unless dragging), so there is no double effect.
        self.bars.borrow_mut().capture_event(ctx, event);
        if ctx.consume_event {
            self.cancel_selection_gesture();
            if m.kind == mouse::Type::Drag {
                // A thumb drag moves the viewport, so it takes over from any
                // in-flight glide and leaves the tail.
                self.cancel_scroll_anim();
                self.activity_reading = false;
                self.follow_tail = false;
            }
            return;
        }
        if m.button.is_wheel() {
            // Scrolling interrupts a plain click, not a held selection.
            self.agent_click = None;
            self.activity_click = None;
            self.last_click = None;
            self.cancel_scroll_anim();
        }
        if m.button == mouse::Button::WheelUp {
            self.follow_tail = false;
        } else if m.button == mouse::Button::WheelDown {
            self.activity_reading = false;
        }
    }

    /// The content width the list lays entries out at: the last viewport width
    /// minus the reserved scrollbar column. Per-entry layout must be queried
    /// at this width to align with the render.
    ///
    /// There is no cursor gutter to subtract: the focus marker is a border
    /// inside the bubble padding, so entries are laid out at the same width in
    /// every mode.
    fn content_width(&self) -> u16 {
        self.last_view.width.saturating_sub(1)
    }

    /// Map a widget-local mouse position to an entry-relative [`SelPos`].
    ///
    /// `m_row`/`m_col` are TranscriptView-local (row 0 = the chat slot's top).
    /// We clamp `m_row` into the viewport, drop the blank top band that
    /// bottom-anchoring leaves above the first entry, add the top entry's
    /// hidden-line offset to get the line from the top entry's start, then walk
    /// realized entries top to bottom (each at most a viewport of rows) until
    /// that line lands inside one. `col` is `m_col` clamped into `[0, width]`
    /// (the scrollbar owns the last column, the far edge is end-of-line).
    /// Returns `None` on an empty transcript, where there is nothing to select.
    fn point_to_sel(&mut self, m_row: i16, m_col: i16) -> Option<SelPos> {
        if self.last_view.width == 0 || self.last_view.height == 0 {
            return None;
        }
        let width = self.content_width();
        let (top_idx, off, top_pad) = {
            let list = self.list.borrow();
            (
                usize::try_from(list.scroll_top()).unwrap_or(0),
                list.scroll_offset(),
                i32::from(list.top_pad()),
            )
        };
        let height = i32::from(self.last_view.height);
        let local_row = i32::from(m_row).clamp(0, (height - 1).max(0));
        // Map the screen row to a content row by dropping the blank top band
        // bottom-anchoring leaves above the first entry. A row inside that band
        // (`local_row < top_pad`) resolves to the first content line rather
        // than a spurious selection above the text. `top_pad` is 0 in the
        // normal top-anchored case, so this is a no-op there.
        let content_row = (local_row - top_pad).max(0);
        // The line from the top entry's first line: the hidden-above offset
        // plus how far down the content the click landed.
        let target = usize::try_from(off)
            .unwrap_or(0)
            .saturating_add(usize::try_from(content_row).unwrap_or(0));
        let content_col = i32::from(m_col).clamp(0, i32::from(width));
        let col = usize::try_from(content_col).unwrap_or(0);

        // Walk entries from the top, subtracting each entry's height until the
        // target line lands inside one.
        let mut remaining = target;
        let mut idx = top_idx;
        while let Some(id) = self.entry_id_at(idx) {
            let h = self.entry_height(id, width);
            if remaining < h {
                return Some(SelPos {
                    entry: id,
                    line: remaining,
                    col,
                });
            }
            remaining -= h;
            idx += 1;
        }
        // The target sits past the last entry (a drag past the bottom on a
        // short transcript), so clamp to the last entry's last line. An empty
        // transcript falls out as `None`.
        let count = self.entry_count();
        let last = self.entry_id_at(count.checked_sub(1)?)?;
        let line = self.entry_height(last, width).saturating_sub(1);
        Some(SelPos {
            entry: last,
            line,
            col,
        })
    }

    /// Return the sub-agent whose box contains this point in the last frame.
    fn subagent_at_point(&self, row: i16, col: i16) -> Option<AgentId> {
        let row = usize::try_from(row).ok()?;
        let col = u16::try_from(col).ok()?;
        if col >= self.agent_hit_width {
            return None;
        }
        self.agent_hit_rows.get(row).copied().flatten()
    }

    fn click_count(&mut self, pos: SelPos, now: Instant) -> u8 {
        let count = self.last_click.map_or(1, |last| {
            let nearby = last.pos.entry == pos.entry
                && last.pos.line == pos.line
                && last.pos.col.abs_diff(pos.col) <= 1;
            if nearby
                && now
                    .checked_duration_since(last.at)
                    .is_some_and(|elapsed| elapsed <= MULTI_CLICK_INTERVAL)
                && last.count < 3
            {
                last.count + 1
            } else {
                1
            }
        });
        self.last_click = Some(LastClick {
            at: now,
            pos,
            count,
        });
        count
    }

    fn selection_for_unit(&mut self, pos: SelPos, unit: SelectionUnit) -> Selection {
        match unit {
            SelectionUnit::Character => Selection {
                anchor: pos,
                caret: pos,
            },
            SelectionUnit::Word => self.word_at(pos),
            SelectionUnit::Line => self.line_at(pos),
        }
    }

    fn line_at(&mut self, pos: SelPos) -> Selection {
        let rows = self.entry_rows(pos.entry, self.content_width());
        if pos.line >= rows.len() {
            return Selection {
                anchor: pos,
                caret: pos,
            };
        }
        Selection {
            anchor: SelPos {
                entry: pos.entry,
                line: pos.line,
                col: 0,
            },
            caret: SelPos {
                entry: pos.entry,
                line: pos.line,
                col: usize::from(self.content_width()),
            },
        }
    }

    fn word_at(&mut self, pos: SelPos) -> Selection {
        let rows = self.entry_rows(pos.entry, self.content_width());
        if pos.line >= rows.len() {
            return Selection {
                anchor: pos,
                caret: pos,
            };
        }

        let mut cells = Vec::new();
        let row = &rows[pos.line];
        let mut col = content_start(row);
        let end = content_end(row);
        while col < end {
            let cell = &row[col];
            let width = usize::from(cell.char.width.max(1));
            let next = col.saturating_add(width).min(row.len());
            let class = word_class(cell.char.grapheme());
            cells.push((
                SelPos {
                    entry: pos.entry,
                    line: pos.line,
                    col,
                },
                SelPos {
                    entry: pos.entry,
                    line: pos.line,
                    col: next,
                },
                class,
            ));
            col = next;
        }

        let Some(mut index) = cells
            .iter()
            .position(|(start, end, _)| pos >= *start && pos < *end)
        else {
            return Selection {
                anchor: pos,
                caret: pos,
            };
        };
        let class = cells[index].2;
        let mut end = index;
        while index > 0 && cells[index - 1].2 == class {
            index -= 1;
        }
        while end + 1 < cells.len() && cells[end + 1].2 == class {
            end += 1;
        }
        Selection {
            anchor: cells[index].0,
            caret: cells[end].1,
        }
    }

    fn extend_unit_selection(origin: Selection, target: Selection) -> Selection {
        if target.caret <= origin.anchor {
            Selection {
                anchor: origin.caret,
                caret: target.anchor,
            }
        } else if target.anchor >= origin.caret {
            Selection {
                anchor: origin.anchor,
                caret: target.caret,
            }
        } else {
            origin
        }
    }

    /// Snapshot the visible sub-agent boxes from the geometry just drawn.
    fn record_agent_hit_map(&mut self) {
        let height = usize::from(self.last_view.height);
        let width = self.content_width();
        let positions = self.drawn_row_positions(height);
        let mut rows = Vec::with_capacity(height);
        let mut activity_rows = Vec::with_capacity(height);

        for pos in positions {
            let Some(pos) = pos else {
                rows.push(None);
                activity_rows.push(None);
                continue;
            };
            let activity = self.activity.borrow();
            let header = activity.header_at(pos.entry, pos.line);
            activity_rows.push(header);
            let chat = self.chat.borrow();
            let agent = chat
                .transcript(chat.active_view())
                .and_then(|transcript| transcript.get(pos.entry))
                .and_then(|entry| match &entry.kind {
                    EntryKind::SubAgent(sub) if activity.body_at(pos.entry, pos.line) => {
                        Some(AgentId::Sub(sub.child))
                    }
                    _ => None,
                });
            rows.push(agent);
        }

        self.agent_hit_rows = rows;
        self.activity_hit_rows = activity_rows;
        self.agent_hit_width = width;
    }

    fn activity_at_point(&self, row: i16, col: i16) -> Option<GroupId> {
        if col < 0 || u16::try_from(col).ok()? >= self.agent_hit_width {
            return None;
        }
        self.activity_hit_rows
            .get(usize::try_from(row).ok()?)
            .copied()
            .flatten()
    }

    fn toggle_activity(&mut self, id: GroupId) {
        self.cancel_scroll_anim();
        self.follow_tail = false;
        self.activity_reading = true;
        self.selection = None;
        let agent = self.chat.borrow().active_view();
        self.activity.borrow_mut().toggle(agent, id);
        self.activity
            .borrow_mut()
            .rebuild(&self.chat.borrow(), *self.display.borrow());
        self.entry_text.clear();
    }

    fn reveal_activity(&mut self, index: usize, entry: EntryId) {
        self.cancel_scroll_anim();
        self.activity
            .borrow_mut()
            .rebuild(&self.chat.borrow(), *self.display.borrow());
        self.entry_rows(entry, self.content_width());
        let line = self.activity.borrow().selected_line().unwrap_or(0);
        let mut list = self.list.borrow_mut();
        list.cursor = u32::try_from(index).expect("entry index fits u32");
        let cursor = list.cursor;
        list.jump_to_item(cursor);
        list.scroll_lines(i32::try_from(line).unwrap_or(i32::MAX));
    }

    /// Drive the free-form selection from a left-button mouse event. Called
    /// only after the bars declined the event, so a scrollbar-thumb drag
    /// scrolls rather than selects.
    fn handle_selection_mouse(&mut self, ctx: &mut EventContext, m: &mouse::Mouse) {
        // A release or drag after cancellation does not belong to this widget's
        // selection, even if a highlight remains from the completed gesture.
        if matches!(m.kind, mouse::Type::Drag | mouse::Type::Release)
            && self.selection_origin.is_none()
        {
            return;
        }
        match m.kind {
            mouse::Type::Press => {
                let Some(pos) = self.point_to_sel(m.row, m.col) else {
                    return;
                };
                let count = if m.mods.is_empty() {
                    self.click_count(pos, Instant::now())
                } else {
                    self.last_click = None;
                    1
                };
                self.agent_click = if count == 1 && m.mods.is_empty() {
                    self.subagent_at_point(m.row, m.col)
                } else {
                    None
                };
                self.activity_click = if count == 1 && m.mods.is_empty() {
                    self.activity_at_point(m.row, m.col)
                } else {
                    None
                };
                self.selection_unit = match count {
                    2 => SelectionUnit::Word,
                    3 => SelectionUnit::Line,
                    _ => SelectionUnit::Character,
                };
                let selection = self.selection_for_unit(pos, self.selection_unit);
                self.selection = Some(selection);
                self.selection_origin = Some(selection);
                self.follow_tail = false;
                ctx.capture_mouse();
                ctx.redraw = true;
            }
            mouse::Type::Drag => {
                self.agent_click = None;
                self.activity_click = None;
                self.last_click = None;
                // Dragging past the top or bottom edge auto-scrolls by the
                // overshoot so a selection can span more than one screen. The
                // revealed rows extend the selection on subsequent frames. A
                // manual drag-scroll supersedes any in-flight glide.
                let height = i16::try_from(self.last_view.height).unwrap_or(i16::MAX);
                if m.row < 0 {
                    self.cancel_scroll_anim();
                    self.list.borrow_mut().scroll_lines(i32::from(m.row));
                } else if m.row >= height {
                    self.cancel_scroll_anim();
                    self.list
                        .borrow_mut()
                        .scroll_lines(i32::from(m.row - height + 1));
                }
                let Some(caret) = self.point_to_sel(m.row, m.col) else {
                    ctx.redraw = true;
                    return;
                };
                let target = self.selection_for_unit(caret, self.selection_unit);
                if let Some(origin) = self.selection_origin {
                    self.selection = Some(Self::extend_unit_selection(origin, target));
                }
                ctx.redraw = true;
            }
            mouse::Type::Release => {
                let fold = self.activity_click.take().filter(|id| {
                    m.mods.is_empty() && self.activity_at_point(m.row, m.col) == Some(*id)
                });
                let released_agent = if m.mods.is_empty() {
                    self.subagent_at_point(m.row, m.col)
                } else {
                    None
                };
                let observe = self
                    .agent_click
                    .take()
                    .filter(|id| Some(*id) == released_agent);
                if let Some(sel) = self.selection {
                    if sel.anchor == sel.caret {
                        // A plain click (no drag) clears the selection.
                        self.selection = None;
                    } else {
                        // Select-to-copy: a real range copies to the clipboard
                        // via OSC 52 and stays highlighted until the next click
                        // or Esc. A range that covers only blank margin extracts
                        // nothing, so we neither copy nor toast (the clipboard
                        // is left untouched).
                        let width = self.content_width();
                        let text = self.extract_selection(width, sel.anchor, sel.caret);
                        if !text.is_empty() {
                            // Report the copy to the toast. Count graphemes, so
                            // a multi-byte character (or an emoji) reads as one.
                            let chars = text.graphemes(true).count();
                            crate::toasts::push_copy_toast(&self.toasts, chars);
                            ctx.copy_to_clipboard(text);
                        }
                    }
                    ctx.redraw = true;
                }
                self.selection_origin = None;
                self.selection_unit = SelectionUnit::Character;
                if let Some(id) = fold {
                    self.toggle_activity(id);
                    self.last_click = None;
                    ctx.redraw = true;
                }
                if let Some(id) = observe
                    && let Some(on_observe) = self.on_observe_agent.as_mut()
                {
                    on_observe(id);
                }
            }
            mouse::Type::Motion => {}
        }
    }

    /// Clickable row positions from the list's last completed layout geometry.
    /// The trailing spacer of each entry is left unmapped.
    fn drawn_row_positions(&self, height: usize) -> Vec<Option<RowPos>> {
        let list = self.list.borrow();
        let mut idx = usize::try_from(list.scroll_top()).unwrap_or(0);
        let mut line = usize::try_from(list.scroll_offset()).unwrap_or(0);
        let pad = usize::from(list.top_pad()).min(height);
        let mut rows = vec![None; pad];

        let item_height = |idx: usize| {
            // A hidden (zero-height) entry reports a true 0 here so the walk
            // stays aligned with the composited list, which gives it no row.
            usize::try_from(
                list.item_top_line(idx + 1)
                    .saturating_sub(list.item_top_line(idx)),
            )
            .unwrap_or(usize::MAX)
        };
        let mut current = self.entry_id_at(idx).map(|id| (id, item_height(idx)));
        for _ in pad..height {
            while let Some((_, current_height)) = current {
                if line < current_height {
                    break;
                }
                idx += 1;
                line = 0;
                current = self.entry_id_at(idx).map(|id| (id, item_height(idx)));
            }
            match current {
                Some((entry, current_height)) if line + 1 < current_height => {
                    rows.push(Some(RowPos { entry, line }));
                    line += 1;
                }
                Some(_) => {
                    rows.push(None);
                    line += 1;
                }
                None => rows.push(None),
            }
        }
        rows
    }

    /// For each of the `height` visible screen rows, the `(entry, line)` it
    /// displays, or `None` for a row past the end of content.
    ///
    /// Walks realized entries once from the top, so it is O(viewport) rather
    /// than O(viewport * entries). The top entry's hidden-above offset seeds
    /// the starting line within that entry. When bottom-anchoring leaves a
    /// blank band above the first entry, that band's rows come out as `None`.
    fn visible_row_positions(&mut self, height: usize) -> Vec<Option<RowPos>> {
        let width = self.content_width();
        let (top_idx, off, top_pad) = {
            let list = self.list.borrow();
            (
                usize::try_from(list.scroll_top()).unwrap_or(0),
                usize::try_from(list.scroll_offset()).unwrap_or(0),
                usize::from(list.top_pad()),
            )
        };
        let mut out: Vec<Option<RowPos>> = Vec::with_capacity(height);
        // Bottom-anchoring leaves `top_pad` blank rows above the first entry.
        // Those screen rows show no content, so emit them as `None` before
        // walking the entries. `top_pad` is 0 in the normal top-anchored case.
        let pad = top_pad.min(height);
        for _ in 0..pad {
            out.push(None);
        }
        let mut idx = top_idx;
        // The first content row shows the top entry's line `off`, the rows
        // before it being hidden above the top edge.
        let mut line = off;
        // The current entry and its height, refreshed as the walk crosses
        // entries. `entry_id_at` and `entry_height` each take a short
        // `self.chat` borrow, so we call them one after another, never nested.
        let mut current = match self.entry_id_at(idx) {
            Some(id) => Some((id, self.entry_height(id, width))),
            None => None,
        };
        for _ in 0..(height - pad) {
            // Advance past any entries the running line has walked off the end
            // of. A hidden (zero-height) entry is consumed here too, so a screen
            // row may cross more than one entry, but the walk stays bounded by
            // the entry count.
            while let Some((_, h)) = current {
                if line < h {
                    break;
                }
                idx += 1;
                line = 0;
                current = match self.entry_id_at(idx) {
                    Some(id) => Some((id, self.entry_height(id, width))),
                    None => None,
                };
            }
            match current {
                Some((id, _)) => {
                    out.push(Some(RowPos { entry: id, line }));
                    line += 1;
                }
                None => out.push(None),
            }
        }
        out
    }

    /// Paint the active selection's highlight over the composed frame.
    ///
    /// Runs after the bars surface is composed into `surface`. We read the
    /// composited cells back out and push a top-most overlay that copies every
    /// cell verbatim except the selected ones, whose background is set to the
    /// selection color. The cached entry rows are never touched: the highlight
    /// lives only on this per-frame copy, so it is never baked in and tracks
    /// the content as the viewport scrolls.
    fn paint_selection(&mut self, surface: &mut Surface, sel: Selection) {
        let (min, max) = if sel.anchor <= sel.caret {
            (sel.anchor, sel.caret)
        } else {
            (sel.caret, sel.anchor)
        };
        let width = usize::from(self.content_width());
        let selection_bg = self.styles.selection_bg;

        let grid = surface_rows(surface);
        let height = grid.len();
        if height == 0 {
            return;
        }
        // The `(entry, line)` shown at each screen row. Selection endpoints
        // compare against these as `(entry, line)` tuples, in document order.
        let row_positions = self.visible_row_positions(height);
        let lo = (min.entry, min.line);
        let hi = (max.entry, max.line);
        // Nothing to paint when no visible row falls in the selected range.
        let any_covered = row_positions
            .iter()
            .flatten()
            .any(|rp| (rp.entry, rp.line) >= lo && (rp.entry, rp.line) <= hi);
        if !any_covered {
            return;
        }

        let mut overlay = Surface::with_size(surface.size);
        for (r, row) in grid.iter().enumerate() {
            // The covered content-column span on this screen row: from the
            // anchor col on the first covered row, up to the caret col on the
            // last, whole rows between.
            let (from, to) = match row_positions.get(r).copied().flatten() {
                Some(rp) => {
                    let here = (rp.entry, rp.line);
                    if here < lo || here > hi {
                        (0, 0)
                    } else if here == lo && here == hi {
                        (min.col, max.col)
                    } else if here == lo {
                        (min.col, width)
                    } else if here == hi {
                        (0, max.col)
                    } else {
                        (0, width)
                    }
                }
                None => (0, 0),
            };
            let (from, to) = (from.min(width), to.min(width));
            // Semantic selection: don't highlight the chrome indent margin, so
            // the painted span matches the copied text.
            let from = from.max(content_start(row));
            let (from, to) = expand_to_graphemes(row, from, to);
            for (c, cell) in row.iter().enumerate() {
                let mut cell = cell.clone();
                if to > from {
                    // Screen col `c` is the content col directly (no gutter).
                    // The scrollbar column sits past `width` and so is never
                    // hit.
                    if c >= from && c < to && !cell.selection_excluded {
                        cell.style.bg = selection_bg;
                        // A highlighted cell is painted, not blank, so
                        // clear `default`. Otherwise the diff's default
                        // fast-path mistakes a highlighted blank cell (a
                        // trailing space or gap inside the selection) for
                        // an untouched one and skips repainting it, which
                        // leaves the highlight torn as the drag redraws.
                        cell.default = false;
                    }
                }
                let (Ok(col), Ok(row_u16)) = (u16::try_from(c), u16::try_from(r)) else {
                    continue;
                };
                overlay.write_cell(col, row_u16, cell);
            }
        }
        surface.children.push(SubSurface {
            origin: RelativePoint { row: 0, col: 0 },
            surface: overlay,
            z_index: 1,
        });
    }
}

/// Set the scrollbar's muted-thumb tints from the transcript palette:
/// a dim thumb that brightens on hover and to the text color while
/// dragged.
fn apply_scrollbar_thumbs(bars: &mut ScrollBars<ListView>, styles: &TranscriptStyles) {
    let thumb = |grapheme: &str, style: Style| Cell {
        char: Character::new(grapheme, 1),
        style,
        ..Cell::default()
    };
    bars.vertical_scrollbar_thumb = thumb("\u{2590}", styles.scrollbar_thumb);
    bars.vertical_scrollbar_hover_thumb = thumb("\u{2588}", styles.scrollbar_thumb);
    bars.vertical_scrollbar_drag_thumb = thumb("\u{2588}", styles.text);
}

impl Widget for TranscriptView {
    fn draw(&mut self, ctx: &DrawContext) -> Surface {
        self.reconcile_model();
        // Stash the presentation state the per-entry text layout reuses, so
        // `entry_rows` wraps under the same cell size and width method the
        // visible render just used. A measuring pass carries the same values,
        // so we stash before the unbounded-height early return below.
        self.cell_size = ctx.cell_size;
        self.width_method = ctx.width_method;
        // A flex parent's measuring pass draws children under an
        // unbounded height. The transcript has no inherent height (its
        // flex share decides it), so report zero and skip the list
        // layout entirely, it needs a bounded viewport.
        if ctx.max.height.is_none() {
            return Surface::with_size(vaxis::vxfw::Size {
                width: ctx.max.width.unwrap_or(0),
                height: 0,
            });
        }
        if ctx.max.size().height == 0 || ctx.max.size().width == 0 {
            self.history_layout = None;
            return Surface::with_size(ctx.max.size());
        }
        // Global render inputs are not fingerprinted per entry, so a change to
        // any of them invalidates every cached surface. Compare against last
        // frame and clear wholesale on a change. These toggles are rare, so a
        // full clear costs one all-miss frame. A width change is handled
        // per-slot (width mismatch = miss), so it needs no global clear.
        let globals = GlobalRenderInputs::read(&self.chat.borrow(), *self.display.borrow());
        if globals != self.last_globals {
            self.cache.borrow_mut().clear();
            // The per-entry text cache keys on the same fingerprint, which also
            // omits these globals, so it must drop with the render cache. A
            // live selection reads the cached rows, so a stale hit here would
            // highlight and copy the pre-toggle wrapping.
            self.entry_text.clear();
            self.last_globals = globals;
        }
        self.activity
            .borrow_mut()
            .rebuild(&self.chat.borrow(), *self.display.borrow());
        self.land_fork_message();
        let count = self.entry_count();
        // Unfetched earlier history has no rows here. The scroll bar still
        // accounts for it, estimated from how many lines the fetched log
        // entries took, so the thumb says how far back the session goes.
        {
            let chat = self.chat.borrow();
            let (shown, earlier) = chat.history_extent();
            let mut list = self.list.borrow_mut();
            let lines = vaxis::vxfw::ScrollableView::content_extent(&*list)
                .unwrap_or(0)
                .saturating_sub(list.lines_above);
            let lines = u64::from(lines);
            list.lines_above = if chat.active_view() == AgentId::Main && shown > 0 {
                u32::try_from(earlier.saturating_mul(lines) / shown).unwrap_or(u32::MAX)
            } else {
                0
            };
        }
        // Focus mode hands the viewport to the item cursor, so follow-tail
        // must neither pin the bottom nor re-engage while it is active, or the
        // auto-scroll fights the cursor navigation.
        let focus_mode = self.in_focus_mode();
        {
            let mut list = self.list.borrow_mut();
            // The builder has no inherent end-of-list knowledge worth
            // walking for, so refresh the exact count every draw. It also
            // makes `scroll_to_bottom` cheap (no builder walk).
            list.item_count = Some(u32::try_from(count).expect("entry count fits u32"));
            if self.follow_tail && !focus_mode {
                list.scroll_to_bottom();
            }
        }
        // The bars draw the list one column narrower and add the thumb
        // when the reconciled scroll says the transcript overflows.
        let bars_surface = self.bars.borrow_mut().draw(ctx);
        self.note_history_layout(ctx.max.size());
        if self.opening_history
            && self.list.borrow().top_pad() > 0
            && self.history_wanted().is_some()
        {
            // Lay out the real entries to decide what to fetch, but publish
            // no partial transcript or hit targets during the opening fill.
            self.agent_hit_rows.clear();
            self.activity_hit_rows.clear();
            self.last_view = Size::default();
            let mut surface = Surface::with_size(ctx.max.size());
            surface.children.push(SubSurface {
                origin: RelativePoint {
                    col: 0,
                    row: i32::from(ctx.max.size().height.saturating_sub(1)),
                },
                surface: RichText::new(vec![TextSpan {
                    text: " Loading session…".into(),
                    style: self.styles.dim,
                    ..TextSpan::default()
                }])
                .draw(ctx),
                z_index: 0,
            });
            return surface;
        }
        self.opening_history = false;
        // The draw reconciled any pending wheel scroll, so "we are at
        // the bottom" is now accurate. Landing there re-engages
        // follow-tail (except in focus mode, where the cursor owns the
        // viewport).
        if !focus_mode && !self.activity_reading && self.list.borrow().is_at_bottom() {
            self.follow_tail = true;
        }
        // Wrap the bars in an opaque full-size surface: the list draws
        // no background of its own (draw_cursor off), and without one
        // stale cells from the previous frame would survive a scroll.
        let mut surface = Surface::with_size(ctx.max.size());
        surface.children.push(SubSurface {
            origin: RelativePoint { col: 0, row: 0 },
            surface: bars_surface,
            z_index: 0,
        });
        // Record the viewport and clickable rows from this completed layout.
        // Mouse events dispatch against this frame until another draw replaces
        // it, even if live entry geometry changes in the meantime.
        self.last_view = ctx.max.size();
        self.note_anchor();
        self.record_agent_hit_map();
        // Paint the selection highlight over the composed frame. A zero-width
        // selection (a plain click) shows nothing.
        if let Some(sel) = self.selection {
            if sel.anchor != sel.caret {
                self.paint_selection(&mut surface, sel);
            }
        }
        surface
    }

    fn capture_event(&mut self, ctx: &mut EventContext, event: &Event) {
        self.reconcile_model();
        // Content-area mouse events target the inner list, so they
        // pass through here on the way down.
        if let Event::Mouse(m) = event {
            if m.button.is_wheel() || m.kind == mouse::Type::Drag {
                self.reader_moved();
            }
            if m.kind == mouse::Type::Drag {
                self.agent_click = None;
                self.activity_click = None;
            }
            self.observe_mouse(ctx, event, m);
        }
    }

    fn handle_event(&mut self, ctx: &mut EventContext, event: &Event) {
        self.reconcile_model();
        // A key is the reader moving again.
        if matches!(event, Event::KeyPress(_)) {
            self.history_paused = false;
        }
        match event {
            Event::Mouse(m) => {
                if !matches!(m.button, mouse::Button::Left | mouse::Button::None)
                    && !m.button.is_wheel()
                {
                    self.cancel_selection_gesture();
                }
                self.observe_mouse(ctx, event, m);
                if ctx.consume_event {
                    return;
                }
                // Thumb hover and press-to-drag live in the bars'
                // bubbling-phase handler.
                self.bars.borrow_mut().handle_event(ctx, event);
                if ctx.consume_event {
                    return;
                }
                // Free-form selection over the content area.
                // Runs only for the left button and only now that the bars
                // declined the event, so a scrollbar-thumb drag scrolls rather
                // than selects. The inner list ignores the left button, so we
                // needn't forward it on.
                if m.button == mouse::Button::Left {
                    self.handle_selection_mouse(ctx, m);
                    return;
                }
                if m.button == mouse::Button::WheelUp {
                    self.follow_tail = false;
                }
                self.list.borrow_mut().handle_event(ctx, event);
            }
            Event::MouseLeave => {
                self.agent_click = None;
                self.activity_click = None;
                self.last_click = None;
                self.bars.borrow_mut().handle_event(ctx, event);
            }
            Event::MouseCaptureLost => {
                self.cancel_selection_gesture();
                self.bars.borrow_mut().handle_event(ctx, event);
            }
            // Focus in/out drive transcript-focus mode: the transcript is "in
            // focus mode" exactly when it is the focused widget. FocusOut
            // also fires when an opening overlay steals focus, which cleanly
            // exits the mode.
            Event::FocusIn => self.enter_focus_mode(ctx),
            Event::FocusOut => {
                self.cancel_selection_gesture();
                self.exit_focus_mode(ctx);
            }
            // Drives the smooth focus and page glides (see `ScrollAnim`), a
            // no-op once the animation is done and the tick chain has stopped.
            Event::Tick => self.advance_scroll_anim(ctx),
            Event::KeyPress(key) => {
                // Esc clears a live selection first, before the focus-mode Esc
                // would leave the mode, so one Esc drops the highlight and a
                // second exits focus.
                if key.matches(Key::ESCAPE, Modifiers::empty()) && self.selection.is_some() {
                    self.selection = None;
                    self.cancel_selection_gesture();
                    return ctx.consume_and_redraw();
                }
                // Item navigation, live only while focused (see
                // `handle_focus_key`).
                self.handle_focus_key(ctx, key);
            }
            _ => {}
        }
    }

    fn wants_events(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {

    use aj_agent::events::AgentEvent;
    use aj_agent::message::AgentMessage;
    use aj_agent::tool::{DiffDetails, TaskKind};
    use aj_app::chat::{
        AssistantEntry, CompactionEntry, EntryId, NoticeEntry, Transcript, UserEntry,
    };
    use aj_app::test_support::{Sent, SpawnOf, Watcher};
    use aj_models::streaming::AssistantMessageEvent;
    use aj_models::types::{
        AssistantContent, AssistantMessage, Message, StopReason, TextContent, ThinkingContent,
        UserContent,
    };
    use vaxis::vxfw::{MaxSize, Size};

    use super::*;

    fn styles() -> TranscriptStyles {
        TranscriptStyles::from_theme(
            &Theme::bundled_dark_with_mode(aj_app::theme::ColorMode::Truecolor),
            TerminalCaps::default(),
        )
    }

    /// The mouse-selection highlight reads the theme's `TextSelectionBg`
    /// token: the macOS selection blue on light themes, a darker blue on
    /// dark themes, and distinct from the menu-cursor band (`SelectedBg`).
    #[test]
    fn selection_bg_uses_the_theme_text_selection_token() {
        use aj_app::theme::ColorMode;
        let light = TranscriptStyles::from_theme(
            &Theme::bundled_light_with_mode(ColorMode::Truecolor),
            TerminalCaps::default(),
        );
        assert_eq!(
            light.selection_bg,
            Color::Rgb([183, 211, 248]),
            "light theme uses the macOS selection blue"
        );
        let dark_theme = Theme::bundled_dark_with_mode(ColorMode::Truecolor);
        let dark = TranscriptStyles::from_theme(&dark_theme, TerminalCaps::default());
        assert_eq!(
            dark.selection_bg,
            Color::Rgb([48, 84, 128]),
            "dark theme uses the darker selection blue"
        );
        assert_ne!(light.selection_bg, dark.selection_bg);
        assert_ne!(
            dark.selection_bg,
            vaxis_color(
                dark_theme.bg_color(ThemeBg::SelectedBg),
                ColorMode::Truecolor
            ),
            "the selection color is distinct from the pick-list band"
        );
    }

    /// `from_theme` carries the `images` gate straight from `TerminalCaps`.
    #[test]
    fn from_theme_carries_images_from_caps() {
        let theme = Theme::bundled_dark_with_mode(aj_app::theme::ColorMode::Truecolor);
        let off = TranscriptStyles::from_theme(&theme, TerminalCaps::default());
        assert!(!off.images, "default caps keep images off");
        let on = TranscriptStyles::from_theme(
            &theme,
            TerminalCaps {
                images: true,
                ..TerminalCaps::default()
            },
        );
        assert!(on.images, "caps.images flows into the styles");
    }

    fn draw_ctx(width: u16, height: u16) -> DrawContext {
        DrawContext {
            min: Size {
                width: 0,
                height: 0,
            },
            max: MaxSize {
                width: Some(width),
                height: Some(height),
            },
            cell_size: Size {
                width: 10,
                height: 20,
            },
            width_method: vaxis::gwidth::Method::Unicode,
        }
    }

    fn assistant_message(content: Vec<AssistantContent>) -> AssistantMessage {
        AssistantMessage {
            content,
            api: "scripted".into(),
            provider: "scripted".into(),
            model: "scripted".into(),
            account: None,
            response_id: None,
            usage: Default::default(),
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 0,
        }
    }

    /// Wrap `kind` in a one-entry transcript, since entries are only
    /// mintable through `Transcript::append`.
    fn transcript_with(kind: EntryKind) -> Transcript {
        let mut t = Transcript::default();
        let _: EntryId = t.append(kind);
        t
    }

    fn joined(spans: &[TextSpan]) -> String {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// Draw the assistant entry's `MarkdownView` at `width` and return its
    /// composited rows.
    fn assistant_markdown_rows(t: &Transcript, show_thinking: bool, width: u16) -> Vec<String> {
        let EntryKind::Assistant(a) = &t.entries()[0].kind else {
            panic!("expected an assistant entry");
        };
        let mut view = build_assistant_markdown(a, show_thinking, false, &styles());
        let surface = view.draw(&crate::test_support::draw_ctx(width, None));
        crate::test_support::rows(&surface)
    }

    /// Draw the compaction entry's `MarkdownView` at `width` and return its
    /// composited rows plus the header's (first visible cell's) style.
    fn compaction_view_rows(t: &Transcript, expanded: bool, width: u16) -> (Vec<String>, Style) {
        let EntryKind::Compaction(c) = &t.entries()[0].kind else {
            panic!("expected a compaction entry");
        };
        let view = build_compaction_markdown(c, expanded, false, &styles());
        // Render through the indented boxed path so the rows carry the shared
        // one-column left indent the transcript applies to every entry.
        let mut widget = EntryWidget::Markdown(view).into_indented_boxed();
        let surface = widget.draw(&crate::test_support::draw_ctx(width, None));
        let rows = crate::test_support::rows(&surface);
        let grid = crate::test_support::flatten(&surface);
        let header_style = grid[0]
            .iter()
            .find(|cell| !cell.char.grapheme().trim().is_empty())
            .map(|cell| cell.style)
            .unwrap_or_default();
        (rows, header_style)
    }

    #[test]
    fn user_entry_spans_are_empty_the_bubble_renders_it() {
        // User entries render through `build_user_bubble`, so the
        // span path only carries the spacer.
        let t = transcript_with(EntryKind::User(UserEntry {
            recorded_settings: None,
            content: vec![UserContent::text("hello")],
            message_id: None,
        }));
        let spans = entry_spans(&t.entries()[0], &styles());
        assert_eq!(joined(&spans), "\n\n");
    }

    /// A long task notification with a recognisable first line and a
    /// tail marker well past [`NOTIFICATION_COLLAPSED_LINES`].
    fn notification() -> TaskNotificationEntry {
        let mut lines = vec!["Background task #1 finished: sleep - exit code 0".to_string()];
        for i in 1..30 {
            lines.push(format!("tick {i}"));
        }
        lines.push("SECRET_TAIL_MARKER".to_string());
        TaskNotificationEntry {
            message_id: None,
            label: "sleep".to_string(),
            kind: aj_agent::message::TaskNotificationKind::Bash,
            outcome: TaskOutcome::Succeeded,
            body: lines.join("\n"),
        }
    }

    fn notification_rows(n: &TaskNotificationEntry, expanded: bool, width: u16) -> Vec<String> {
        let mut bubble = build_task_notification(n, expanded, &styles());
        let surface = bubble.draw(&crate::test_support::draw_ctx(width, None));
        crate::test_support::rows(&surface)
    }

    fn user_bubble_rows(user: &UserEntry, width: u16) -> Vec<String> {
        let mut bubble = build_user_bubble(user, &styles(), None);
        let surface = bubble.draw(&crate::test_support::draw_ctx(width, None));
        crate::test_support::rows(&surface)
    }

    #[test]
    fn user_bubble_paints_the_tint_and_drops_the_prefix() {
        let user = UserEntry {
            recorded_settings: None,
            content: vec![UserContent::text("hello world")],
            message_id: None,
        };
        let s = styles();
        let mut bubble = build_user_bubble(&user, &s, None);
        let surface = bubble.draw(&crate::test_support::draw_ctx(40, None));
        let r = crate::test_support::rows(&surface);
        // One padding row above and below the content, then the
        // untinted spacer row. No `> ` quote prefix: the tint is the
        // whole cue.
        assert_eq!(r.len(), 4, "{r:?}");
        assert_eq!(r[0], "");
        assert_eq!(r[1], " hello world");
        assert_eq!(r[2], "");
        assert_eq!(r[3], "");
        let grid = crate::test_support::flatten(&surface);
        for row in grid.iter().take(3) {
            for cell in row {
                assert_eq!(cell.style.bg, s.user_message_bg);
            }
        }
        assert!(grid[3].iter().all(|c| c.style.bg == Color::Default));
    }

    #[test]
    fn collapsed_notification_folds_to_ten_lines_with_dim_hint() {
        let n = notification();
        let r = notification_rows(&n, false, 80);
        let body = r.join("\n");
        assert!(body.contains("Background task #1 finished"), "{r:?}");
        assert!(!body.contains("SECRET_TAIL_MARKER"), "{r:?}");
        // 10 source lines + the hint row + 2 pads + spacer.
        assert!(
            body.contains("more lines, Alt+O to expand)"),
            "hint present: {r:?}",
        );
        assert_eq!(r.len(), 10 + 1 + 2 + 1, "{r:?}");
        // The hint row is dim, styled like a tool cell's expand hint.
        let s = styles();
        let mut bubble = build_task_notification(&n, false, &s);
        let surface = bubble.draw(&crate::test_support::draw_ctx(80, None));
        let grid = crate::test_support::flatten(&surface);
        let hint_row = &grid[11];
        assert!(
            hint_row
                .iter()
                .filter(|c| !c.char.grapheme().trim().is_empty())
                .all(|c| c.style.dim),
            "hint cells are dim",
        );
    }

    #[test]
    fn notification_bubble_uses_the_outcome_tint() {
        let mut s = styles();
        s.tool_success_bg = Color::Rgb([10, 80, 20]);
        s.tool_error_bg = Color::Rgb([90, 10, 30]);
        assert_ne!(s.tool_success_bg, s.tool_error_bg);
        assert_ne!(s.tool_success_bg, Color::Default);
        assert_ne!(s.tool_error_bg, Color::Default);
        let ctx = crate::test_support::draw_ctx(40, None);
        let bg = |outcome: TaskOutcome| {
            let entry = TaskNotificationEntry {
                message_id: None,
                label: "sleep".into(),
                kind: aj_agent::message::TaskNotificationKind::Bash,
                outcome,
                body: "exit".into(),
            };
            let surface = build_task_notification(&entry, true, &s).draw(&ctx);
            crate::test_support::flatten(&surface)[0][0].style.bg
        };
        // Distinct tints make a swapped outcome mapping observable. A
        // non-zero exit is the command's answer and reads as done.
        assert_eq!(bg(TaskOutcome::Succeeded), s.tool_success_bg);
        assert_eq!(bg(TaskOutcome::Failed { code: Some(1) }), s.tool_success_bg);
        assert_eq!(bg(TaskOutcome::Failed { code: None }), s.tool_error_bg);
        assert_eq!(bg(TaskOutcome::Killed), s.tool_error_bg);
    }

    #[test]
    fn expanded_notification_shows_the_full_body() {
        let n = notification();
        let r = notification_rows(&n, true, 80);
        let body = r.join("\n");
        assert!(body.contains("SECRET_TAIL_MARKER"), "{r:?}");
        assert!(!body.contains("to expand"), "{r:?}");
    }

    /// The focus border paints into the bubble's existing padding, so a
    /// focused bubble has the exact same surface size as an unfocused one.
    /// Gaining or losing focus therefore never reflows the transcript.
    #[test]
    fn focus_border_reuses_the_padding_and_keeps_the_bubble_size() {
        let user = UserEntry {
            recorded_settings: None,
            content: vec![UserContent::text("ciao?")],
            message_id: None,
        };
        let s = styles();
        let label = copy_label_spans(&s);
        let ctx = crate::test_support::draw_ctx(40, None);
        let plain = build_user_bubble(&user, &s, None).draw(&ctx);
        let bordered = build_user_bubble(&user, &s, Some(&label)).draw(&ctx);
        assert_eq!(
            plain.size, bordered.size,
            "the border reuses reserved padding, so no reflow"
        );

        // The bordered bubble draws the heavy corners and the copy hint. The
        // plain one has none of it.
        let grid = crate::test_support::flatten(&bordered);
        let last_col = usize::from(bordered.size.width) - 1;
        let last_row = usize::from(bordered.size.height) - 2; // above the spacer row
        assert_eq!(grid[0][0].char.grapheme(), "\u{250f}", "top-left corner");
        assert_eq!(grid[0][last_col].char.grapheme(), "\u{2513}", "top-right");
        assert_eq!(grid[last_row][0].char.grapheme(), "\u{2517}", "bottom-left");
        assert_eq!(
            grid[last_row][last_col].char.grapheme(),
            "\u{251b}",
            "bottom-right"
        );
        let key = action_shortcut(ACTION_COPY_MESSAGE).expect("copy chord bound");
        assert!(
            crate::test_support::rows(&bordered)[last_row].contains(&format!("{key} to copy")),
            "copy hint on the bottom edge: {:?}",
            crate::test_support::rows(&bordered),
        );

        let plain_grid = crate::test_support::flatten(&plain);
        assert!(
            plain_grid
                .iter()
                .flatten()
                .all(|c| c.char.grapheme() != "\u{250f}"),
            "the unfocused bubble draws no border",
        );
    }

    /// The focus hint renders BOTH the copy and thread shortcuts, each resolved
    /// from the shared keybinding data rather than a hardcoded letter.
    #[test]
    fn focus_hint_renders_both_copy_and_fork_shortcuts_from_binding_data() {
        let user = UserEntry {
            recorded_settings: None,
            content: vec![UserContent::text("ciao?")],
            message_id: None,
        };
        let s = styles();
        let label = copy_label_spans(&s);
        // Wide enough that the whole hint fits on the border's bottom edge.
        let ctx = crate::test_support::draw_ctx(60, None);
        let bordered = build_user_bubble(&user, &s, Some(&label)).draw(&ctx);
        let last_row = usize::from(bordered.size.height) - 2;
        let row = crate::test_support::rows(&bordered)[last_row].clone();

        let copy_key = action_shortcut(ACTION_COPY_MESSAGE).expect("copy chord bound");
        let fork_key = action_shortcut(ACTION_FORK_MESSAGE).expect("thread chord bound");
        assert!(
            row.contains(&format!("{copy_key} to copy  •  {fork_key} to fork")),
            "copy and fork shortcuts separated by a bullet: {row:?}",
        );
    }

    #[test]
    fn long_user_message_is_never_folded() {
        let lines: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
        let user = UserEntry {
            recorded_settings: None,
            content: vec![UserContent::text(lines.join("\n"))],
            message_id: None,
        };
        let r = user_bubble_rows(&user, 80);
        let body = r.join("\n");
        assert!(body.contains("line 29"), "{r:?}");
        assert!(!body.contains("to expand"), "{r:?}");
    }

    #[test]
    fn short_notification_is_not_truncated() {
        let n = TaskNotificationEntry {
            message_id: None,
            label: "sleep".into(),
            kind: aj_agent::message::TaskNotificationKind::Bash,
            outcome: TaskOutcome::Succeeded,
            body: "task #1 done".into(),
        };
        let r = notification_rows(&n, false, 80);
        let body = r.join("\n");
        assert!(body.contains("task #1 done"), "{r:?}");
        assert!(!body.contains("to expand"), "{r:?}");
    }

    #[test]
    fn assistant_entry_renders_blocks_in_order_and_skips_tool_calls() {
        let t = transcript_with(EntryKind::Assistant(AssistantEntry {
            message_id: None,
            message: assistant_message(vec![
                AssistantContent::Thinking(ThinkingContent {
                    thinking: "pondering".into(),
                    thinking_signature: None,
                    redacted: false,
                }),
                // Tool calls render as their own transcript entry, so this
                // block is dropped from the markdown view.
                AssistantContent::ToolCall(aj_models::types::ToolCall {
                    is_raw: false,
                    id: "call-1".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({}),
                }),
                AssistantContent::Text(TextContent {
                    text: "answer\n".into(),
                    text_signature: None,
                }),
            ]),
            finalized: true,
        }));
        let rows = assistant_markdown_rows(&t, true, 80);
        // Segments stack in order with one blank row between them and the
        // trailing spacer, the tool call contributing nothing.
        assert_eq!(rows, vec!["Thinking: pondering", "", "answer", ""]);
    }

    /// An assistant entry gets the shared one-column indent when boxed, like
    /// the notice and compaction entries. The raw markdown starts flush at
    /// column zero (see the test above); the indent is added by
    /// `into_indented_boxed`.
    #[test]
    fn assistant_entry_is_indented_one_column_when_boxed() {
        let t = transcript_with(EntryKind::Assistant(AssistantEntry {
            message_id: None,
            message: assistant_message(vec![AssistantContent::Text(TextContent {
                text: "answer".into(),
                text_signature: None,
            })]),
            finalized: true,
        }));
        let EntryKind::Assistant(a) = &t.entries()[0].kind else {
            panic!("expected an assistant entry");
        };
        let view = build_assistant_markdown(a, false, false, &styles());
        let mut widget = EntryWidget::Markdown(view).into_indented_boxed();
        let surface = widget.draw(&crate::test_support::draw_ctx(40, None));
        let rows = crate::test_support::rows(&surface);
        assert_eq!(rows[0], " answer", "assistant text at column one: {rows:?}");
    }

    #[test]
    fn hidden_thinking_renders_placeholder() {
        let t = transcript_with(EntryKind::Assistant(AssistantEntry {
            message_id: None,
            message: assistant_message(vec![AssistantContent::Thinking(ThinkingContent {
                thinking: "secret".into(),
                thinking_signature: None,
                redacted: false,
            })]),
            finalized: true,
        }));
        let rows = assistant_markdown_rows(&t, false, 80);
        // A collapsed block with a body advertises the expand chord, resolved
        // from the shared binding data (the thinking-toggle chord, alt+t by
        // default), not the tools-expand chord (alt+o).
        let key = action_shortcut(ACTION_THINKING_TOGGLE).unwrap();
        assert_eq!(
            rows,
            vec![format!("Thinking… ({key} to expand)"), String::new()]
        );
        let tools_key = action_shortcut(aj_app::keybindings::ACTION_TOOLS_EXPAND).unwrap();
        assert_ne!(key, tools_key, "the two chords differ by default");
        assert!(
            !rows[0].contains(&tools_key),
            "the hint uses the thinking-toggle chord, not tools-expand: {rows:?}",
        );
    }

    #[test]
    fn hidden_thinking_without_body_suppresses_the_hint() {
        // A body-less collapsed block has nothing to reveal, so it stays a bare
        // placeholder with no expand hint.
        let t = transcript_with(EntryKind::Assistant(AssistantEntry {
            message_id: None,
            message: assistant_message(vec![AssistantContent::Thinking(ThinkingContent {
                thinking: String::new(),
                thinking_signature: None,
                redacted: false,
            })]),
            finalized: true,
        }));
        let rows = assistant_markdown_rows(&t, false, 80);
        assert_eq!(rows, vec!["Thinking…", ""]);
    }

    #[test]
    fn redacted_thinking_renders_marker_even_when_expanded() {
        let t = transcript_with(EntryKind::Assistant(AssistantEntry {
            message_id: None,
            message: assistant_message(vec![AssistantContent::Thinking(ThinkingContent {
                thinking: String::new(),
                thinking_signature: Some("opaque".into()),
                redacted: true,
            })]),
            finalized: true,
        }));
        let rows = assistant_markdown_rows(&t, true, 80);
        assert_eq!(rows, vec!["[Redacted thinking: ]", ""]);
    }

    #[test]
    fn vaxis_color_downsamples_rgb_only_in_color256_mode() {
        let rgb = ThemeRgb::Rgb(0x00, 0xd7, 0xff);
        // Truecolor keeps the 24-bit triple. Color256 folds it to the
        // shared `rgb_to_256` index (identical to the `aj` frontend).
        assert_eq!(
            vaxis_color(rgb, ColorMode::Truecolor),
            Color::Rgb([0x00, 0xd7, 0xff])
        );
        assert_eq!(
            vaxis_color(rgb, ColorMode::Color256),
            Color::Index(rgb_to_256(0x00, 0xd7, 0xff))
        );
        // Explicit palette indices and terminal-default pass through in
        // both modes.
        assert_eq!(
            vaxis_color(ThemeRgb::Ansi256(5), ColorMode::Color256),
            Color::Index(5)
        );
        assert_eq!(
            vaxis_color(ThemeRgb::Default, ColorMode::Color256),
            Color::Default
        );
    }

    #[test]
    fn notice_levels_pick_their_style() {
        let s = styles();
        for (level, style) in [
            (NoticeLevel::Info, s.dim),
            (NoticeLevel::Warning, s.warning),
            (NoticeLevel::Error, s.error),
        ] {
            let t = transcript_with(EntryKind::Notice(NoticeEntry {
                level,
                text: "note".into(),
                entry: None,
            }));
            let spans = entry_spans(&t.entries()[0], &s);
            assert_eq!(spans[0].style, style);
        }
    }

    /// Notice and usage rows get the shared one-column left indent when boxed,
    /// lining them up with the tool bubbles' content column. The spans
    /// themselves carry no leading space, the indent is a blank first column
    /// from the entry's `Padding` wrapper.
    #[test]
    fn notice_and_usage_rows_are_inset_one_column() {
        let s = styles();
        let t = transcript_with(EntryKind::Notice(NoticeEntry {
            level: NoticeLevel::Info,
            text: "note".into(),
            entry: None,
        }));
        // The raw spans carry no inset.
        let spans = entry_spans(&t.entries()[0], &s);
        assert_eq!(joined(&spans), "note\n\n");
        // Boxed, the text starts at column one over a blank first column.
        let rows = indented_rich_rows(&t.entries()[0], &s, 40);
        assert_eq!(rows[0], " note", "text at column one: {rows:?}");

        let t = transcript_with(EntryKind::RoundUsage(aj_app::chat::RoundUsageEntry {
            agent_id: aj_agent::events::AgentId::Main,
            source_entry: None,
            usage: aj_agent::types::TokenUsage {
                accumulated_input: 0,
                turn_input: 0,
                accumulated_output: 0,
                turn_output: 0,
                accumulated_cache_write: 0,
                turn_cache_write: 0,
                accumulated_cache_read: 0,
                turn_cache_read: 0,
            },
        }));
        let spans = entry_spans(&t.entries()[0], &s);
        assert!(joined(&spans).starts_with("Token Usage"), "{spans:?}");
        let rows = indented_rich_rows(&t.entries()[0], &s, 40);
        assert!(rows[0].starts_with(" Token Usage"), "{rows:?}");
    }

    /// Render an entry that goes through the `Rich` arm of the builder
    /// (notice, usage, sub-agent stub) via the indented boxed path, returning
    /// its rows.
    fn indented_rich_rows(entry: &Entry, styles: &TranscriptStyles, width: u16) -> Vec<String> {
        let mut widget =
            EntryWidget::Rich(RichText::new(entry_spans(entry, styles))).into_indented_boxed();
        let surface = widget.draw(&crate::test_support::draw_ctx(width, None));
        crate::test_support::rows(&surface)
    }

    /// A notice's SGR strikethrough markers are parsed into struck spans: the
    /// wrapped run is struck while the surrounding text is not. This fails if
    /// the Notice arm stops parsing markers and emits a single literal span.
    #[test]
    fn notice_strikethrough_markers_become_struck_spans() {
        let t = transcript_with(EntryKind::Notice(NoticeEntry {
            level: NoticeLevel::Info,
            text: "pre \x1b[9mstruck\x1b[29m post".into(),
            entry: None,
        }));
        let spans = entry_spans(&t.entries()[0], &styles());
        let struck = spans
            .iter()
            .find(|s| s.text == "struck")
            .expect("the struck run is its own span");
        assert!(struck.style.strikethrough, "the marked run renders struck");
        for s in &spans {
            if s.text.contains("pre") || s.text.contains("post") {
                assert!(
                    !s.style.strikethrough,
                    "text outside the markers is not struck: {s:?}"
                );
            }
        }
    }

    /// A realistic context notice in the shape `build_context_notice` emits
    /// (the `  - ` bullet outside the strike markers, the disabled skill's
    /// content inside) strikes only the skill content: the bullet and the
    /// `Context:` and `builtin` rows stay unstruck. This locks the
    /// bullet-not-struck contract against a real context row, not a synthetic
    /// marker.
    #[test]
    fn context_notice_strikes_skill_content_not_the_bullet() {
        let t = transcript_with(EntryKind::Notice(NoticeEntry {
            level: NoticeLevel::Info,
            text: "Context:\n  - builtin (system prompt)\n  - \
                   \x1b[9m~/x/SKILL.md (skill: y, disabled)\x1b[29m"
                .into(),
            entry: None,
        }));
        let spans = entry_spans(&t.entries()[0], &styles());
        let struck = spans
            .iter()
            .find(|s| s.style.strikethrough)
            .expect("the disabled skill row is struck");
        assert!(
            struck.text.contains("disabled") && struck.text.contains("SKILL.md"),
            "the struck span carries the skill content and path: {struck:?}"
        );
        for s in &spans {
            if s.text.contains("  - ") || s.text.contains("Context:") || s.text.contains("builtin")
            {
                assert!(
                    !s.style.strikethrough,
                    "the bullet, header, and builtin rows stay unstruck: {s:?}"
                );
            }
        }
    }

    /// The freed percentage rounds from the token delta and clamps at
    /// 0 when occupancy didn't drop.
    #[test]
    fn compaction_header_states_freed_percentage_and_clamps() {
        assert_eq!(
            compaction_header(100_000, Some(25_000)),
            "Context compacted: 100k → 25k tokens (freed 75%)",
        );
        assert_eq!(
            compaction_header(1_000, Some(2_000)),
            "Context compacted: 1.0k → 2.0k tokens (freed 0%)",
        );
        assert_eq!(
            compaction_header(0, Some(0)),
            "Context compacted: 0 → 0 tokens (freed 0%)",
        );
        // A checkpoint stored without what it left states no reduction.
        assert_eq!(
            compaction_header(100_000, None),
            "Context compacted: 100k tokens before",
        );
    }

    fn compaction(summary: &str) -> Transcript {
        transcript_with(EntryKind::Compaction(CompactionEntry {
            tokens_before: 100_000,
            tokens_after: Some(25_000),
            summary: summary.into(),
            entry: None,
        }))
    }

    #[test]
    fn collapsed_compaction_hides_summary_and_advertises_expand() {
        let t = compaction("secret summary body");
        let (rows, header) = compaction_view_rows(&t, false, 100);
        let text = rows.join("\n");
        assert!(text.contains("Context compacted"), "{text:?}");
        assert!(text.contains("(freed 75%)"), "{text:?}");
        assert!(text.contains("(Alt+O to expand)"), "{text:?}");
        assert!(!text.contains("secret summary body"), "{text:?}");
        assert!(rows[0].starts_with(' '), "one-column inset: {rows:?}");
        assert_eq!(header, styles().dim, "dim header");
    }

    /// With nothing to reveal there is nothing to advertise.
    #[test]
    fn collapsed_compaction_without_summary_has_no_expand_hint() {
        let t = compaction("");
        let (rows, _) = compaction_view_rows(&t, false, 100);
        assert!(!rows.join("\n").contains("to expand"), "{rows:?}");
    }

    #[test]
    fn expanded_compaction_shows_summary_after_a_blank_row() {
        let t = compaction("the full summary body");
        let (rows, _) = compaction_view_rows(&t, true, 100);
        let text = rows.join("\n");
        assert!(!text.contains("to expand"), "{text:?}");
        // Header, one blank separator row, then the markdown summary.
        assert!(rows[0].contains("tokens (freed 75%)"), "{rows:?}");
        assert_eq!(rows[1], "", "blank row between header and body: {rows:?}");
        assert!(rows[2].contains("the full summary body"), "{rows:?}");
    }

    /// A full draw over a populated model must not panic and must pin
    /// the tail while follow-tail is engaged.
    #[test]
    fn draw_renders_bottom_of_a_long_transcript() {
        let chat = chat_with_notices(50);
        let mut view = transcript_view(&chat);

        let surface = view.draw(&draw_ctx(40, 10));
        assert_eq!(surface.size.height, 10);
        assert!(view.follow_tail, "short draw at bottom keeps follow-tail");
        // The last visible child is the final entry (spacer included).
        assert!(view.list.borrow().is_at_bottom());
    }

    /// A fresh short transcript sits at the bottom of the chat slot, so the
    /// first entry lands just above the editor rather than at row 0. Under
    /// top-anchoring the content would start at row 0, which is the mutation
    /// this guards against.
    #[test]
    fn short_transcript_bottom_anchors_the_first_entry() {
        let chat = chat_with_notices(1);
        let mut view = transcript_view(&chat);

        let surface = view.draw(&draw_ctx(40, 10));
        let rows = crate::test_support::rows(&surface);
        assert_eq!(rows.len(), 10, "{rows:?}");

        // The single notice is short, so the top of the slot is blank and the
        // entry sits at the bottom.
        assert_eq!(
            rows[0], "",
            "top row must be blank, not the entry: {rows:?}"
        );
        let content_row = rows
            .iter()
            .position(|r| r.contains("row 0"))
            .expect("the notice renders somewhere");
        assert!(
            content_row >= 8,
            "the first entry sits near the bottom, at row {content_row}: {rows:?}"
        );
    }

    /// A chat model with `n` one-line notice rows (two transcript rows
    /// each, counting the spacer).
    fn chat_with_notices(n: usize) -> Rc<RefCell<ChatState>> {
        use aj_agent::events::AgentSettings;

        let mut chat = ChatState::new(AgentSettings {
            context_window: 0,
            provider: "scripted".into(),
            model_id: "scripted".into(),
            thinking: "off".into(),
            thinking_display: "default".into(),
            speed: "standard".into(),
            verbosity: "default".into(),
        });
        let mut lifecycle = aj_app::session::AgentLifecycle::default();
        for i in 0..n {
            let _ = aj_app::chat::reduce(
                &mut chat,
                &mut lifecycle,
                aj_agent::events::AgentEvent::Notice {
                    agent_id: aj_agent::events::AgentId::Main,
                    text: format!("row {i}"),
                },
            );
        }
        Rc::new(RefCell::new(chat))
    }

    fn transcript_view(chat: &Rc<RefCell<ChatState>>) -> TranscriptView {
        let theme = Theme::bundled_dark_with_mode(aj_app::theme::ColorMode::Truecolor);
        TranscriptView::new(
            Rc::clone(chat),
            &theme,
            Rc::new(std::cell::Cell::new(false)),
            Rc::new(RefCell::new(None)),
            Rc::default(),
            Rc::new(RefCell::new(ImageStore::default())),
            Rc::default(),
        )
    }

    /// A chat whose Main transcript alternates user and assistant messages:
    /// `user 0`, `assistant 0`, `user 1`, ..., for `n` user messages. The user
    /// entries land at the even indices (0, 2, 4, ...) with an assistant reply
    /// between them, so transcript-focus stepping must skip the assistant
    /// entries to move message to message.
    /// Where turn `i`'s prompt stands in a transcript of
    /// [`chat_with_user_messages`]: a turn is its prompt, the response and
    /// the response's usage row.
    fn user_row(i: u32) -> u32 {
        i * 3
    }

    fn chat_with_user_messages(n: usize) -> Rc<RefCell<ChatState>> {
        let chat = empty_chat();
        let mut host = Watcher::default();
        for i in 0..n {
            apply(&chat, &mut host, user_end(&format!("user {i}")));
            apply(
                &chat,
                &mut host,
                assistant_message_end(text_message(&format!("assistant {i}"))),
            );
        }
        chat
    }

    fn mouse(col: i16, row: i16, kind: mouse::Type) -> Event {
        mouse_with_mods(col, row, kind, mouse::Modifiers::empty())
    }

    fn mouse_with_mods(col: i16, row: i16, kind: mouse::Type, mods: mouse::Modifiers) -> Event {
        Event::Mouse(mouse::Mouse {
            col,
            row,
            xoffset: 0,
            yoffset: 0,
            button: mouse::Button::Left,
            mods,
            kind,
        })
    }

    /// The scrollbar thumb draws in the reserved last column only when
    /// the transcript overflows the viewport.
    #[test]
    fn thumb_draws_only_when_the_transcript_overflows() {
        // Fifty two-row entries overflow the 10-row viewport. Follow-tail
        // pins the viewport to the bottom, so the thumb sits at the bar's
        // lower end.
        let chat = chat_with_notices(50);
        let mut view = transcript_view(&chat);
        let surface = view.draw(&draw_ctx(40, 10));
        let grid = crate::test_support::flatten(&surface);
        let thumb_rows: Vec<usize> = (0..10)
            .filter(|&row| grid[row][39].char.grapheme() == "\u{2590}")
            .collect();
        assert_eq!(thumb_rows, vec![9], "thumb pinned to the bottom");

        // One entry fits: no thumb, a blank gutter column.
        let chat = chat_with_notices(1);
        let mut view = transcript_view(&chat);
        let surface = view.draw(&draw_ctx(40, 10));
        let grid = crate::test_support::flatten(&surface);
        for row in &grid {
            assert_eq!(row[39].char.grapheme(), " ");
        }
    }

    /// Dragging the thumb jumps the viewport and disengages
    /// follow-tail, and a drag that lands back at the bottom re-engages
    /// it, the same rule wheel scrolling follows.
    #[test]
    fn thumb_drag_disengages_follow_tail_until_back_at_bottom() {
        // An 11-row viewport over fifty two-row entries: the one-row
        // thumb sits at bar row 10 while follow-tail pins the bottom.
        let chat = chat_with_notices(50);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 11);
        let _ = view.draw(&ctx);
        assert!(view.follow_tail);

        // The bar column hit-tests to the bars directly, so here we drive the
        // transcript's forwarding path via handle_event, where the bars grab
        // the press.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(39, 10, mouse::Type::Press));
        assert!(ec.consume_event, "the thumb grabbed the press");
        assert!(view.follow_tail, "a press alone does not disengage");

        // Drags over the content area target the inner list, so they
        // arrive via the capturing phase. Dragging to the top jumps the
        // viewport there and disengages follow-tail.
        let mut ec = EventContext::new();
        view.capture_event(&mut ec, &mouse(20, 0, mouse::Type::Drag));
        assert!(ec.consume_event, "the drag was intercepted");
        assert!(!view.follow_tail, "dragging disengages follow-tail");
        let surface = view.draw(&ctx);
        let rows = crate::test_support::rows(&surface);
        assert!(rows[0].contains("row 0"), "{rows:?}");
        assert!(!view.follow_tail, "not at the bottom, still disengaged");

        // Dragging back to the bar's end lands the viewport at the
        // bottom, which the post-draw check turns into re-engagement.
        let mut ec = EventContext::new();
        view.capture_event(&mut ec, &mouse(20, 10, mouse::Type::Drag));
        assert!(!view.follow_tail, "re-engage waits for the draw");
        let _ = view.draw(&ctx);
        assert!(view.follow_tail, "landing at the bottom re-engages");
        let mut ec = EventContext::new();
        view.capture_event(&mut ec, &mouse(20, 10, mouse::Type::Release));
        assert!(ec.consume_event, "the release ends the drag");
    }

    /// Wheel-up disengages follow-tail whether it arrives at this view
    /// (bar column, or direct forwarding) or in the capturing phase on
    /// its way to the inner list.
    #[test]
    fn wheel_up_disengages_follow_tail_in_both_phases() {
        let chat = chat_with_notices(50);
        let ctx = draw_ctx(40, 10);
        let wheel_up = Event::Mouse(mouse::Mouse {
            col: 20,
            row: 5,
            xoffset: 0,
            yoffset: 0,
            button: mouse::Button::WheelUp,
            mods: mouse::Modifiers::empty(),
            kind: mouse::Type::Press,
        });

        let mut view = transcript_view(&chat);
        let _ = view.draw(&ctx);
        assert!(view.follow_tail);
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &wheel_up);
        assert!(!view.follow_tail, "handle_event path disengages");

        let mut view = transcript_view(&chat);
        let _ = view.draw(&ctx);
        assert!(view.follow_tail);
        let mut ec = EventContext::new();
        view.capture_event(&mut ec, &wheel_up);
        assert!(!ec.consume_event, "the wheel still reaches the list");
        assert!(!view.follow_tail, "capture path disengages");
    }

    /// PageUp disengages follow-tail and scrolls the transcript up; paging
    /// back down to the bottom re-engages it.
    /// Earlier history is asked for only once the reader nears the top of
    /// what is loaded. A page landing in front leaves the viewport on the
    /// rows it showed, and Home keeps asking until the session's start.
    #[test]
    fn earlier_history_is_fetched_near_the_top_and_lands_without_moving_the_view() {
        let page = |n| {
            Rc::try_unwrap(chat_with_notices(n))
                .ok()
                .unwrap()
                .into_inner()
        };
        let chat = chat_with_notices(50);
        chat.borrow_mut().set_history_start(101);
        chat.borrow_mut().note_log_end(150);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        let _ = view.draw(&ctx);
        assert_eq!(view.history_wanted(), None, "nothing while at the tail");
        assert!(view.list.borrow().lines_above > 0, "the bar counts it");

        view.page_up(&mut EventContext::new());
        let _ = view.draw(&ctx);
        assert_eq!(view.history_wanted(), None, "still far from the top");
        for _ in 0..3 {
            view.page_up(&mut EventContext::new());
        }
        let before = crate::test_support::rows(&view.draw(&ctx));
        assert_eq!(view.history_wanted(), Some(400));
        chat.borrow_mut()
            .prepend_history(page(30), AgentId::Main, 41);
        assert_eq!(crate::test_support::rows(&view.draw(&ctx)), before);
        assert_eq!(view.list.borrow().item_count, Some(80));

        view.scroll_to_top(&mut EventContext::new());
        assert_eq!(view.history_wanted(), Some(4000), "Home wants the rest");
        chat.borrow_mut().prepend_history(page(7), AgentId::Main, 1);
        let _ = view.draw(&ctx);
        assert_eq!(view.list.borrow().scroll_top(), 0, "Home ends at the top");
        assert_eq!(view.list.borrow().lines_above, 0);
        assert_eq!(view.history_wanted(), None, "nothing is left");
    }

    #[test]
    fn thread_tree_seek_stops_when_the_fork_message_is_visible() {
        let chat = chat_with_notices(80);
        chat.borrow_mut().set_history_start(400);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(60, 12);
        view.draw(&ctx);
        let earlier = chat_with_user_messages(40);
        let index = user_row(25);
        let anchor = match &earlier
            .borrow()
            .transcript(AgentId::Main)
            .unwrap()
            .entries()[usize::try_from(index).unwrap()]
        .kind
        {
            EntryKind::User(u) => u.message_id.clone().unwrap(),
            _ => panic!(),
        };
        view.seek_fork(Some(anchor));
        view.draw(&ctx);
        assert_eq!(view.history_wanted(), Some(MAX_HISTORY_PAGE));
        let page = Rc::try_unwrap(earlier).ok().unwrap().into_inner();
        chat.borrow_mut().prepend_history(page, AgentId::Main, 100);
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert!(rows.iter().any(|r| r.contains("user 25")), "{rows:?}");
        assert_eq!(view.history_wanted(), None);
    }

    #[test]
    fn opening_history_waits_for_visible_rows_and_grows_unproductive_pages() {
        let activity = || {
            let chat = empty_chat();
            apply(
                &chat,
                &mut Watcher::default(),
                assistant_message_end(assistant_message(vec![thinking("hidden activity")])),
            );
            Rc::try_unwrap(chat).ok().unwrap().into_inner()
        };
        let chat = Rc::new(RefCell::new(activity()));
        chat.borrow_mut().set_history_start(10_000);
        let mut view = focused_view(&chat);
        let ctx = draw_ctx(80, 12);
        assert_eq!(view.history_wanted(), None, "layout decides what is needed");
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert!(rows.iter().any(|row| row.contains("Loading session…")));
        assert!(!rows.iter().any(|row| row.contains("thinking")));
        assert_eq!(view.history_wanted(), Some(400));

        for (start, limit) in [
            (9000, 800),
            (8000, 1600),
            (7000, 3200),
            (6000, 4000),
            (5000, 4000),
        ] {
            chat.borrow_mut()
                .prepend_history(activity(), AgentId::Main, start);
            assert_eq!(view.history_wanted(), None, "the page needs a layout first");
            let rows = crate::test_support::rows(&view.draw(&ctx));
            assert!(rows.iter().any(|row| row.contains("Loading session…")));
            assert!(!rows.iter().any(|row| row.contains("thinking")));
            assert_eq!(view.history_wanted(), Some(limit));
            let _ = view.draw(&ctx);
            assert_eq!(
                view.history_wanted(),
                Some(limit),
                "redraws do not grow a request"
            );
        }

        let older = Rc::try_unwrap(chat_with_notices(20))
            .ok()
            .unwrap()
            .into_inner();
        chat.borrow_mut()
            .prepend_history(older, AgentId::Main, 4000);
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert!(!rows.iter().any(|row| row.contains("Loading session…")));
        assert!(rows.iter().any(|row| row.contains("thinking ×6")));
        assert!(rows.iter().any(|row| row.contains("row 19")));
        assert_eq!(
            view.history_wanted(),
            Some(400),
            "visible progress resets the page size"
        );
    }

    #[test]
    fn opening_history_releases_short_or_failed_views_and_resets_for_a_new_model() {
        let chat = chat_with_notices(1);
        chat.borrow_mut().set_history_start(101);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&draw_ctx(40, 0));
        assert_eq!(
            view.history_wanted(),
            None,
            "a zero-height slot asks for nothing"
        );
        assert!(
            crate::test_support::rows(&view.draw(&ctx))
                .join("\n")
                .contains("Loading session…")
        );
        view.pause_history();
        let rows = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(rows.contains("row 0"));
        assert!(!rows.contains("Loading session…"));
        assert_eq!(view.history_wanted(), None);

        view.page_up(&mut EventContext::new());
        let rows = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(
            rows.contains("row 0"),
            "retrying does not hide what was shown"
        );
        assert_eq!(view.history_wanted(), Some(400));

        let fresh = chat_with_user_messages(1);
        fresh.borrow_mut().set_history_start(101);
        *chat.borrow_mut() = Rc::try_unwrap(fresh).ok().unwrap().into_inner();
        assert!(
            crate::test_support::rows(&view.draw(&ctx))
                .join("\n")
                .contains("Loading session…")
        );
        for _ in 0..2 {
            let mut events = EventContext::new();
            view.handle_event(&mut events, &mouse(2, 8, mouse::Type::Press));
            view.handle_event(&mut events, &mouse(2, 8, mouse::Type::Release));
            assert!(
                view.selection.is_none(),
                "the loading notice exposes no text selection"
            );
            assert!(
                !events
                    .cmds
                    .iter()
                    .any(|cmd| matches!(cmd, vaxis::vxfw::Command::CopyToClipboard(_)))
            );
        }
        view.handle_event(&mut EventContext::new(), &Event::FocusIn);
        assert!(
            crate::test_support::rows(&view.draw(&ctx))
                .join("\n")
                .contains("Loading session…")
        );
        assert_eq!(
            view.focused_message_text(),
            None,
            "no keyboard copy of hidden text"
        );
        assert!(
            view.focused_thread().is_none(),
            "no branch from hidden text"
        );
        let page = Rc::try_unwrap(chat_with_notices(1))
            .ok()
            .unwrap()
            .into_inner();
        chat.borrow_mut().prepend_history(page, AgentId::Main, 1);
        let rows = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(rows.contains("row 0"));
        assert!(!rows.contains("Loading session…"));
        assert_eq!(
            view.history_wanted(),
            None,
            "the whole short session is shown"
        );
    }

    #[test]
    fn a_full_opening_view_still_prefetches_near_the_top() {
        let chat = chat_with_notices(10);
        chat.borrow_mut().set_history_start(101);
        let mut view = transcript_view(&chat);
        let rows = crate::test_support::rows(&view.draw(&draw_ctx(40, 8))).join("\n");
        assert!(rows.contains("row 9"));
        assert!(!rows.contains("Loading session…"));
        assert!(view.is_following_tail());
        assert_eq!(view.list.borrow().top_pad(), 0);
        assert_eq!(view.history_wanted(), Some(400));
    }

    #[test]
    fn page_up_disengages_and_page_down_reengages_follow_tail() {
        // Fifty two-row entries over a 10-row viewport, so the transcript is
        // much taller than the page.
        let chat = chat_with_notices(50);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        assert!(view.follow_tail, "opens following the tail");
        let bottom = crate::test_support::rows(&view.draw(&ctx));

        // Page up: follow-tail disengages and the viewport moves.
        view.page_up(&mut EventContext::new());
        assert!(!view.follow_tail, "paging up disengages follow-tail");
        let scrolled = crate::test_support::rows(&view.draw(&ctx));
        assert_ne!(scrolled, bottom, "the viewport moved up off the bottom");
        assert!(
            !view.list.borrow().is_at_bottom(),
            "no longer at the bottom"
        );
        assert!(!view.follow_tail, "still scrolled up, still disengaged");

        // Page back down to the bottom. A page turn that lands exactly on the
        // last row keeps the list's `has_more` set (it reports "at bottom"
        // only once a scroll overshoots the end, matching the wheel), so page
        // down until it re-engages, the way a user holding PageDown does.
        for _ in 0..4 {
            view.page_down(&mut EventContext::new());
            let _ = view.draw(&ctx);
            if view.follow_tail {
                break;
            }
        }
        assert!(
            view.follow_tail,
            "returning to the bottom re-engages follow-tail"
        );
        let returned = crate::test_support::rows(&view.draw(&ctx));
        assert_eq!(returned, bottom, "back at the bottom frame");
    }

    /// Editor-mode Home pins the viewport to the absolute top and disengages
    /// follow-tail, and End re-engages follow-tail so the viewport lands back
    /// at the bottom (the global Home/End chords).
    #[test]
    fn scroll_to_top_and_bottom_move_the_viewport_in_editor_mode() {
        let chat = chat_with_notices(50);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        assert!(view.follow_tail, "opens following the tail");
        assert!(!view.in_focus_mode(), "editor mode: no item cursor");

        // Home jumps to the absolute top: the first row is item 0's first line
        // and follow-tail is off.
        view.scroll_to_top(&mut EventContext::new());
        assert!(!view.follow_tail, "Home disengages follow-tail");
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert!(rows[0].contains("row 0"), "top of the transcript: {rows:?}");
        assert_eq!(
            view.list.borrow().scroll_top(),
            0,
            "pinned to the first item"
        );
        assert_eq!(view.list.borrow().scroll_offset(), 0, "at its first line");
        assert!(
            !view.list.borrow().is_at_bottom(),
            "the top of a tall transcript is not the bottom"
        );

        // End re-engages follow-tail and the next draw lands back at the
        // bottom's last row.
        view.scroll_to_bottom(&mut EventContext::new());
        assert!(view.follow_tail, "End re-engages follow-tail");
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert!(view.list.borrow().is_at_bottom(), "back at the bottom");
        assert!(
            rows.join("\n").contains("row 49"),
            "shows the last row: {rows:?}"
        );
    }

    /// Resuming follow-tail is the host-facing counterpart to editor-mode End:
    /// it cancels stale motion and pins the next draw to the live bottom.
    #[test]
    fn resume_follow_tail_cancels_motion_and_lands_at_the_bottom() {
        let chat = chat_with_notices(50);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        view.scroll_to_top(&mut EventContext::new());
        let _ = view.draw(&ctx);
        assert!(
            !view.list.borrow().is_at_bottom(),
            "starts away from the tail"
        );

        view.scroll_anim = Some(ScrollAnim {
            total: 20.0,
            applied: 0.0,
            completion: ScrollCompletion::Page,
            start: Instant::now(),
            duration: Duration::from_millis(100),
        });
        view.resume_follow_tail();
        assert!(view.follow_tail, "follow-tail re-engaged");
        assert!(view.scroll_anim.is_none(), "stale glide cancelled");

        let _ = view.draw(&ctx);
        assert!(view.list.borrow().is_at_bottom(), "next draw pins the tail");
    }

    /// In focus mode the Home/End chords move the item cursor to the first /
    /// last user message rather than scrolling the viewport, matching the
    /// `g` / `G` jumps.
    #[test]
    fn scroll_to_top_and_bottom_move_the_item_cursor_in_focus_mode() {
        // User messages at indices 0, 2, 4, 6, 8; assistant replies between.
        let chat = chat_with_user_messages(5);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);

        // Enter focus mode: the cursor lands on the last user message (index
        // 8), skipping the assistant reply after it.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        let _ = view.draw(&ctx);
        assert!(view.in_focus_mode(), "focus mode is on");
        assert_eq!(
            view.list.borrow().cursor,
            user_row(4),
            "cursor on the last user message"
        );

        // Home moves the cursor to the first user message; follow-tail stays
        // off (the cursor owns the viewport in focus mode).
        view.scroll_to_top(&mut EventContext::new());
        assert_eq!(
            view.list.borrow().cursor,
            user_row(0),
            "Home moves to the first user message"
        );
        assert!(!view.follow_tail, "focus mode keeps follow-tail disengaged");

        // End moves the cursor back to the last user message.
        view.scroll_to_bottom(&mut EventContext::new());
        assert_eq!(
            view.list.borrow().cursor,
            user_row(4),
            "End moves to the last user message"
        );
        assert!(!view.follow_tail, "focus mode keeps follow-tail disengaged");
    }

    /// Switching the active view opens the switched-to view at its bottom
    /// with follow-tail engaged (scroll position is per view). The host
    /// runs `set_active_view` then `reset_to_tail` on the switch; this drives
    /// that sequence from a scrolled-up main view and checks the switched-to
    /// view opens pinned to its own bottom.
    #[test]
    fn switching_active_view_reengages_follow_tail() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        // A tall main transcript.
        for i in 0..50 {
            apply(
                &chat,
                &mut host,
                AgentEvent::Notice {
                    agent_id: AgentId::Main,
                    text: format!("main row {i}"),
                },
            );
        }
        // A sub-agent with an equally tall transcript to switch to.
        spawn_sub(&chat, &mut host);
        for i in 0..50 {
            apply(
                &chat,
                &mut host,
                AgentEvent::Notice {
                    agent_id: AgentId::Sub(0),
                    text: format!("sub row {i}"),
                },
            );
        }

        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        assert!(view.follow_tail);

        // Scroll the main view up so follow-tail is off; a plain redraw does
        // not re-engage it, so only an explicit reset can.
        view.page_up(&mut EventContext::new());
        let _ = view.draw(&ctx);
        assert!(!view.follow_tail, "paged up on the main view");
        let _ = view.draw(&ctx);
        assert!(!view.follow_tail, "a plain redraw does not re-engage");

        // The host's switch sequence: swap the model's view, then reset the
        // transcript to the tail so the switched-to view opens at its bottom.
        chat.borrow_mut().set_active_view(AgentId::Sub(0));
        view.reset_to_tail();
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert!(view.follow_tail, "reset_to_tail re-engages on the switch");
        assert!(
            view.list.borrow().is_at_bottom(),
            "at the sub view's bottom"
        );
        assert!(
            rows.join("\n").contains("sub row 49"),
            "shows the sub view's last row: {rows:?}"
        );
    }

    // ---- Transcript-focus mode -------------------------------------------

    fn key_press(codepoint: u32, mods: Modifiers) -> Event {
        Event::KeyPress(Key {
            codepoint,
            mods,
            ..Key::default()
        })
    }

    /// FocusIn enters focus mode and disengages follow-tail (so cursor
    /// navigation is not fought by auto-scroll). FocusOut leaves it again.
    /// The mode lives on the shared flag (`in_focus_mode`), not `draw_cursor`,
    /// which stays off in every mode (the border is the marker).
    #[test]
    fn focus_in_enters_focus_mode_and_disengages_follow_tail() {
        // User messages at indices 0, 2, 4, 6, 8; assistant replies between.
        let chat = chat_with_user_messages(5);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        assert!(view.follow_tail, "opens following the tail");
        assert!(!view.in_focus_mode(), "not focused at construction");
        assert!(
            !view.list.borrow().draw_cursor,
            "the cursor gutter stays off"
        );

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        assert!(view.in_focus_mode(), "FocusIn enters focus mode");
        assert!(
            !view.list.borrow().draw_cursor,
            "focus mode does not turn the gutter on"
        );
        assert!(!view.follow_tail, "FocusIn disengages follow-tail");
        // The cursor lands on the last user message (index 8, not the trailing
        // assistant reply), and a draw keeps follow-tail off even though the
        // viewport sits at the bottom.
        let _ = view.draw(&ctx);
        assert!(!view.follow_tail, "focus mode keeps follow-tail disengaged");
        assert_eq!(
            view.list.borrow().cursor,
            user_row(4),
            "cursor on the last user message"
        );

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusOut);
        assert!(!view.in_focus_mode(), "FocusOut leaves focus mode");
    }

    /// `b` is inert in a sub-agent view: `focused_thread` returns `None`
    /// even with the cursor on a sub-agent user row, so no thread anchor can be
    /// armed there. Anchoring the user thread head at a sub-agent user message
    /// would splice the user thread onto a sub thread, the data-
    /// corruption path the Main-view gate guards. `focused_message_text` still
    /// resolves, proving the `None` comes from the view gate and not from an
    /// empty or non-user cursor.
    #[test]
    fn focused_fork_is_none_in_a_sub_agent_view() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        // A real user thread point, so the None below is the sub-view gate, not
        // an empty session.
        apply(&chat, &mut host, user_end("main message"));
        apply(
            &chat,
            &mut host,
            assistant_message_end(text_message("main reply")),
        );
        // A sub-agent whose task prompt lands as a user row.
        spawn_sub(&chat, &mut host);
        apply(
            &chat,
            &mut host,
            Sent::message(
                AgentId::Sub(0),
                AgentMessage::wire(Message::User(aj_models::types::UserMessage::text(
                    "sub task prompt",
                ))),
            ),
        );

        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        // Switch to the sub view and focus its last user row, as the host does.
        chat.borrow_mut().set_active_view(AgentId::Sub(0));
        view.reset_to_tail();
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        let _ = view.draw(&ctx);

        assert!(view.in_focus_mode(), "the sub view is in focus mode");
        assert_eq!(
            view.focused_message_text().as_deref(),
            Some("sub task prompt"),
            "the cursor sits on the sub-agent user row"
        );
        assert!(
            view.focused_thread().is_none(),
            "the thread anchor is inert in a sub-agent view"
        );
    }
    /// the cursor between user messages, skipping the assistant entries, and
    /// `g` / `G` jump to the first / last user message. The step keys clamp at
    /// the ends and are ignored while the transcript is not focused. (Tab and
    /// Home/End reach focus mode through the global chords, tested elsewhere.)
    #[test]
    fn nav_keys_step_between_user_messages_only_while_focused() {
        // User messages at indices 0, 2, 4, 6, 8; assistant replies between.
        let chat = chat_with_user_messages(5);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);

        // Not focused: nav keys are ignored (no cursor, nothing moves).
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::UP, Modifiers::empty()));
        assert!(!ec.consume_event, "unfocused: the key falls through");
        assert_eq!(
            view.list.borrow().cursor,
            user_row(0),
            "unfocused: cursor unmoved"
        );

        // Enter focus mode: the cursor lands on the last user message.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        let _ = view.draw(&ctx);
        assert_eq!(view.list.borrow().cursor, user_row(4));

        // Up / k / Ctrl+P step to the next-older user message, skipping the
        // assistant reply between (index 8 -> 6 -> 4 -> 2).
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::UP, Modifiers::empty()));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(3),
            "Up steps to the previous user message"
        );
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(u32::from('k'), Modifiers::empty()));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(2),
            "k steps to the previous user message"
        );
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(u32::from('p'), Modifiers::CTRL));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(1),
            "Ctrl+P steps to the previous user message"
        );

        // Down / j / Ctrl+N / Shift+Tab step to the next-newer user message.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(u32::from('j'), Modifiers::empty()));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(2),
            "j steps to the next user message"
        );
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::DOWN, Modifiers::empty()));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(3),
            "Down steps to the next user message"
        );
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::TAB, Modifiers::SHIFT));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(4),
            "Shift+Tab steps to the next user message"
        );
        // At the last user message, stepping newer clamps.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::DOWN, Modifiers::empty()));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(4),
            "Down clamps at the last"
        );

        // g / G jump to the first / last user message.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(u32::from('g'), Modifiers::empty()));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(0),
            "g jumps to the first user message"
        );
        // At the first user message, stepping older clamps.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::UP, Modifiers::empty()));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(0),
            "Up clamps at the first"
        );

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(u32::from('g'), Modifiers::SHIFT));
        assert_eq!(
            view.list.borrow().cursor,
            user_row(4),
            "G jumps to the last user message"
        );
    }

    /// Esc while focused invokes the exit callback (the host wires it to
    /// refocus the editor). It is inert while the transcript is not focused.
    #[test]
    fn esc_invokes_the_exit_focus_callback_while_focused() {
        let chat = chat_with_notices(5);
        let mut view = transcript_view(&chat);
        let fired = Rc::new(std::cell::Cell::new(0u32));
        {
            let fired = Rc::clone(&fired);
            view.set_on_exit_focus(Box::new(move |_ctx| {
                fired.set(fired.get() + 1);
            }));
        }
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);

        // Unfocused: Esc is ignored, the callback does not fire.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::ESCAPE, Modifiers::empty()));
        assert_eq!(fired.get(), 0, "unfocused Esc does not fire the callback");

        // Focus, then Esc fires the callback exactly once.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::ESCAPE, Modifiers::empty()));
        assert_eq!(fired.get(), 1, "focused Esc fires the exit callback");
        assert!(ec.consume_event, "Esc is consumed");
    }

    /// Esc out of focus mode lands the viewport at the live bottom: it
    /// re-engages follow-tail, and the exit's `FocusOut` then lets the next
    /// draw pin the viewport there.
    #[test]
    fn esc_exit_lands_at_the_bottom() {
        let chat = chat_with_user_messages(6);
        let mut view = transcript_view(&chat);
        view.set_on_exit_focus(Box::new(|_ctx| {}));
        let ctx = draw_ctx(40, 8);
        let _ = view.draw(&ctx);

        // Enter focus and scroll up to the first user message.
        view.handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = view.draw(&ctx);
        view.scroll_to_top(&mut EventContext::new());
        let _ = view.draw(&ctx);
        assert!(!view.follow_tail, "focus mode keeps follow-tail off");
        assert!(
            !view.list.borrow().is_at_bottom(),
            "scrolled up off the bottom"
        );

        // A glide is in flight (simulated: this non-Rc view can't arm one
        // itself), so Esc must cancel it as well as re-engaging follow-tail.
        view.scroll_anim = Some(ScrollAnim {
            total: -20.0,
            applied: 0.0,
            completion: ScrollCompletion::Page,
            start: Instant::now(),
            duration: Duration::from_millis(100),
        });

        // Esc re-engages follow-tail and exits. The exit's FocusOut clears
        // focus mode, and the next draw pins the viewport to the bottom.
        view.handle_event(
            &mut EventContext::new(),
            &key_press(Key::ESCAPE, Modifiers::empty()),
        );
        assert!(view.follow_tail, "Esc re-engages follow-tail");
        assert!(
            view.scroll_anim.is_none(),
            "Esc cancelled the in-flight glide"
        );
        view.handle_event(&mut EventContext::new(), &Event::FocusOut);
        assert!(!view.in_focus_mode(), "exited focus mode");
        let _ = view.draw(&ctx);
        assert!(
            view.list.borrow().is_at_bottom(),
            "rests at the live bottom"
        );
    }

    /// Losing focus without Esc (an overlay steals it, firing a bare
    /// `FocusOut`) must NOT jump to the bottom: only Esc re-engages follow-tail,
    /// so a scrolled-up transcript keeps its position under an overlay.
    #[test]
    fn overlay_steal_preserves_the_scroll_position() {
        let chat = chat_with_user_messages(6);
        let mut view = transcript_view(&chat);
        view.set_on_exit_focus(Box::new(|_ctx| {}));
        let ctx = draw_ctx(40, 8);
        let _ = view.draw(&ctx);

        view.handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = view.draw(&ctx);
        view.scroll_to_top(&mut EventContext::new());
        let _ = view.draw(&ctx);
        assert!(
            !view.list.borrow().is_at_bottom(),
            "scrolled up off the bottom"
        );

        // A bare FocusOut (not the Esc chord) exits the mode but leaves
        // follow-tail off, so the next draw keeps the scrolled-up position.
        view.handle_event(&mut EventContext::new(), &Event::FocusOut);
        assert!(!view.in_focus_mode(), "exited focus mode");
        assert!(
            !view.follow_tail,
            "an overlay steal does not re-engage the tail"
        );
        let _ = view.draw(&ctx);
        assert!(
            !view.list.borrow().is_at_bottom(),
            "scroll position preserved under the overlay"
        );
    }

    /// Entering focus mode and navigating an empty transcript must not
    /// underflow the item index or panic. The user-message scan finds nothing,
    /// so every step is a no-op that leaves the cursor at 0.
    #[test]
    fn focus_mode_on_an_empty_transcript_is_safe() {
        let chat = chat_with_notices(0);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        assert_eq!(view.entry_count(), 0, "the transcript is empty");
        assert!(!view.has_user_message(), "no user message to step to");

        // FocusIn lands the cursor on item 0 (there is nothing else to land
        // on) and a draw of the empty, focused list does not panic.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        assert!(view.in_focus_mode(), "FocusIn enters focus mode");
        assert_eq!(
            view.list.borrow().cursor,
            0,
            "cursor clamps to 0 when empty"
        );
        let _ = view.draw(&ctx);

        // Every nav key is a clamped no-op on an empty list, none underflow.
        // Home/End reach focus mode through the global chord, so exercise the
        // methods it dispatches to rather than the widget's own keys.
        for k in [
            key_press(Key::UP, Modifiers::empty()),
            key_press(Key::DOWN, Modifiers::empty()),
            key_press(u32::from('g'), Modifiers::empty()),
            key_press(u32::from('g'), Modifiers::SHIFT),
        ] {
            let mut ec = EventContext::new();
            view.handle_event(&mut ec, &k);
            assert_eq!(view.list.borrow().cursor, 0, "cursor stays at 0 when empty");
        }
        view.scroll_to_top(&mut EventContext::new());
        assert_eq!(view.list.borrow().cursor, 0, "scroll_to_top stays at 0");
        view.scroll_to_bottom(&mut EventContext::new());
        assert_eq!(view.list.borrow().cursor, 0, "scroll_to_bottom stays at 0");
        let _ = view.draw(&ctx);
    }

    /// A notices-only transcript (splash / startup warnings, no user message)
    /// reports no user message, so the enter-focus chord (guarded on
    /// [`has_user_message`](TranscriptView::has_user_message)) does not engage.
    /// Even if focus were forced, landing on the last user message is a no-op.
    #[test]
    fn no_user_message_does_not_engage_focus() {
        let chat = chat_with_notices(5);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        assert!(
            !view.has_user_message(),
            "notices are not user messages, so nothing to step to"
        );

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        let _ = view.draw(&ctx);
        assert_eq!(
            view.list.borrow().cursor,
            0,
            "no user message: landing is a no-op, cursor stays at 0"
        );
    }

    /// Transcript-focus navigation steps between user prompts only, so a
    /// task notification is never a focus stop. The notice sits between two
    /// real prompts and must be skipped.
    #[test]
    fn transcript_focus_skips_task_notifications() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, user_end("first prompt"));
        apply(
            &chat,
            &mut host,
            task_notification_end("sleep", TaskOutcome::Succeeded, "done"),
        );
        apply(&chat, &mut host, user_end("second prompt"));
        let view = transcript_view(&chat);
        // Entries: user(0), notification(1), user(2). Only the two user
        // prompts are focus stops; the notice at index 1 is skipped.
        assert_eq!(view.user_message_indices(), vec![0, 2]);
    }

    /// One user message: entering lands on it and prev/next are no-ops that
    /// keep the cursor on it (nothing older or newer to step to).
    #[test]
    fn one_user_message_prev_next_are_no_ops() {
        // Index 0: user, index 1: assistant reply.
        let chat = chat_with_user_messages(1);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let _ = view.draw(&ctx);
        assert!(view.has_user_message(), "the transcript has a user message");

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        let _ = view.draw(&ctx);
        assert_eq!(
            view.list.borrow().cursor,
            user_row(0),
            "lands on the only user message"
        );

        view.focus_prev_user_message(&mut EventContext::new());
        assert_eq!(
            view.list.borrow().cursor,
            user_row(0),
            "nothing older to step to"
        );
        view.focus_next_user_message(&mut EventContext::new());
        assert_eq!(
            view.list.borrow().cursor,
            user_row(0),
            "nothing newer to step to"
        );
    }

    /// A focus step that must move the viewport more than a line glides there
    /// over several frames instead of snapping: the cursor lands on the target
    /// at once, the viewport lags, and driving the tick chain to completion
    /// leaves it exactly where the instant snap would have (a self-ref-less
    /// reference view that snaps is the oracle).
    #[test]
    fn focus_scroll_glides_to_the_snap_destination() {
        let chat = chat_with_user_messages(6);
        let ctx = draw_ctx(40, 6);

        // Oracle: a view with no self-reference, so its focus steps snap.
        let mut oracle = transcript_view(&chat);
        let _ = oracle.draw(&ctx);
        oracle.handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = oracle.draw(&ctx);
        oracle.scroll_to_top(&mut EventContext::new());
        let oracle_rows = crate::test_support::rows(&oracle.draw(&ctx));
        let oracle_top = oracle.list.borrow().scroll_top();
        let oracle_off = oracle.list.borrow().scroll_offset();
        assert_eq!(
            oracle.list.borrow().cursor,
            user_row(0),
            "snapped onto the first message"
        );

        // Subject: identical steps, but behind an `Rc` with a self-reference,
        // so the jump to the top animates.
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);
        view.borrow_mut()
            .handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = view.borrow_mut().draw(&ctx);
        settle_scroll_anim(&view, &ctx); // drain any enter-focus glide first
        let before_top = view.borrow().list.borrow().scroll_top();

        view.borrow_mut().scroll_to_top(&mut EventContext::new());
        assert!(
            view.borrow().scroll_anim.is_some(),
            "a multi-message jump up animates rather than snapping"
        );
        assert_eq!(
            view.borrow().list.borrow().cursor,
            user_row(0),
            "the cursor lands on the target immediately"
        );
        assert_eq!(
            view.borrow().list.borrow().scroll_top(),
            before_top,
            "the viewport has not jumped yet"
        );

        settle_scroll_anim(&view, &ctx);
        let rows = crate::test_support::rows(&view.borrow_mut().draw(&ctx));
        assert_eq!(
            view.borrow().list.borrow().scroll_top(),
            oracle_top,
            "the glide lands on the snap's top item"
        );
        assert_eq!(
            view.borrow().list.borrow().scroll_offset(),
            oracle_off,
            "the glide lands on the snap's line offset"
        );
        assert_eq!(
            rows, oracle_rows,
            "the glide's final frame matches the snap"
        );
    }

    /// Advance through deterministic animation frames and redraw. Intermediate
    /// draws measure newly visible items before the final focus snap.
    fn settle_scroll_anim(view: &Rc<RefCell<TranscriptView>>, ctx: &DrawContext) {
        let Some((start, duration)) = ({
            let view = view.borrow();
            view.scroll_anim
                .as_ref()
                .map(|anim| (anim.start, anim.duration))
        }) else {
            return;
        };
        for frame in 1..=10 {
            let now = start + duration.mul_f64(f64::from(frame) / 10.0);
            view.borrow_mut()
                .advance_scroll_anim_at(&mut EventContext::new(), now);
            let _ = view.borrow_mut().draw(ctx);
        }
    }

    /// Editor-mode page scrolling glides the viewport instead of snapping, and
    /// the glide lands where the instant page scroll would (a self-ref-less
    /// reference view that snaps is the oracle).
    #[test]
    fn page_scroll_glides_to_the_snap_destination() {
        let chat = chat_with_notices(50);
        let ctx = draw_ctx(40, 10);

        // Oracle: no self-reference, so page_up snaps.
        let mut oracle = transcript_view(&chat);
        let _ = oracle.draw(&ctx);
        oracle.page_up(&mut EventContext::new());
        let oracle_rows = crate::test_support::rows(&oracle.draw(&ctx));
        let oracle_top = oracle.list.borrow().scroll_top();
        let oracle_off = oracle.list.borrow().scroll_offset();

        // Subject: identical page_up, but with a self-reference so it glides.
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);
        let before_top = view.borrow().list.borrow().scroll_top();

        view.borrow_mut().page_up(&mut EventContext::new());
        assert!(
            view.borrow().scroll_anim.is_some(),
            "page up off the bottom animates"
        );
        assert!(!view.borrow().follow_tail, "page up disengages follow-tail");
        assert_eq!(
            view.borrow().list.borrow().scroll_top(),
            before_top,
            "the viewport has not jumped yet"
        );

        settle_scroll_anim(&view, &ctx);
        let rows = crate::test_support::rows(&view.borrow_mut().draw(&ctx));
        assert_eq!(view.borrow().list.borrow().scroll_top(), oracle_top);
        assert_eq!(view.borrow().list.borrow().scroll_offset(), oracle_off);
        assert_eq!(
            rows, oracle_rows,
            "the glide's final frame matches the snap"
        );
    }

    /// A page glide is inert at the edge it heads for: paging down at the
    /// bottom and up at the top start no animation.
    #[test]
    fn page_scroll_is_inert_at_the_edge() {
        let chat = chat_with_notices(50);
        let ctx = draw_ctx(40, 10);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);

        // Opens at the bottom, so page down cannot move.
        assert!(view.borrow().list.borrow().is_at_bottom());
        view.borrow_mut().page_down(&mut EventContext::new());
        assert!(
            view.borrow().scroll_anim.is_none(),
            "page down at the bottom is inert"
        );

        // Jump to the top (editor-mode Home snaps), then page up cannot move.
        view.borrow_mut().scroll_to_top(&mut EventContext::new());
        let _ = view.borrow_mut().draw(&ctx);
        assert_eq!(view.borrow().list.borrow().scroll_top(), 0);
        view.borrow_mut().page_up(&mut EventContext::new());
        assert!(
            view.borrow().scroll_anim.is_none(),
            "page up at the top is inert"
        );
    }

    /// A page glide moves the viewport gradually: one frame in, the top line
    /// sits strictly between the start and the settled destination, so the
    /// glide is not a disguised instant jump.
    #[test]
    fn page_glide_moves_gradually() {
        let chat = chat_with_notices(50);
        let ctx = draw_ctx(40, 10);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);

        let before = top_line(&view);
        view.borrow_mut().page_up(&mut EventContext::new());

        // Halfway through: the viewport has moved up, but not all the way.
        let halfway = {
            let view = view.borrow();
            let anim = view.scroll_anim.as_ref().expect("animation in flight");
            anim.start + anim.duration / 2
        };
        view.borrow_mut()
            .advance_scroll_anim_at(&mut EventContext::new(), halfway);
        let _ = view.borrow_mut().draw(&ctx);
        let mid = top_line(&view);

        settle_scroll_anim(&view, &ctx);
        let _ = view.borrow_mut().draw(&ctx);
        let end = top_line(&view);

        assert!(end < before, "page up moved the viewport toward the top");
        assert!(
            end < mid && mid < before,
            "one frame lands strictly between start ({before}) and end ({end}): mid={mid}"
        );
    }

    /// A second page press while a page glide is in flight carries the
    /// unfinished travel, so two rapid presses reach the same cumulative
    /// position two instant page scrolls would (an oracle proves the target).
    #[test]
    fn page_glide_retarget_reaches_the_cumulative_destination() {
        let chat = chat_with_notices(50);
        let ctx = draw_ctx(40, 10);

        // Oracle: two instant page scrolls up from the bottom. `page_up`
        // (not raw `scroll_lines`) disengages follow-tail, else the draw
        // re-pins the viewport to the bottom.
        let mut oracle = transcript_view(&chat);
        let _ = oracle.draw(&ctx);
        oracle.page_up(&mut EventContext::new());
        oracle.page_up(&mut EventContext::new());
        let _ = oracle.draw(&ctx);
        let oracle_line = top_line_view(&oracle);

        // Subject: two page_up presses with no tick between them, so the second
        // carries the first glide's full (un-applied) travel.
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);
        view.borrow_mut().page_up(&mut EventContext::new());
        view.borrow_mut().page_up(&mut EventContext::new());
        settle_scroll_anim(&view, &ctx);
        let _ = view.borrow_mut().draw(&ctx);

        assert_eq!(
            top_line(&view),
            oracle_line,
            "two rapid page ups land where two instant page ups would"
        );
    }

    /// Paging back down with the glide re-engages follow-tail once the viewport
    /// reaches the bottom, so streaming resumes (the instant-path counterpart is
    /// `page_up_disengages_and_page_down_reengages_follow_tail`).
    #[test]
    fn page_glide_down_reengages_follow_tail() {
        let chat = chat_with_notices(50);
        let ctx = draw_ctx(40, 10);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);

        view.borrow_mut().page_up(&mut EventContext::new());
        settle_scroll_anim(&view, &ctx);
        assert!(!view.borrow().follow_tail, "paged up, follow-tail off");

        // Page down (gliding) until follow-tail re-engages at the bottom.
        for _ in 0..8 {
            view.borrow_mut().page_down(&mut EventContext::new());
            settle_scroll_anim(&view, &ctx);
            let _ = view.borrow_mut().draw(&ctx);
            if view.borrow().follow_tail {
                break;
            }
        }
        assert!(
            view.borrow().follow_tail,
            "gliding down to the bottom re-engages follow-tail"
        );
        assert!(view.borrow().list.borrow().is_at_bottom());
    }

    /// `at_scroll_end` reports the edge for the direction it is asked about,
    /// not the other one (guards the direction sign the early-stop relies on).
    #[test]
    fn at_scroll_end_reports_the_edge_for_each_direction() {
        let chat = chat_with_notices(50);
        let ctx = draw_ctx(40, 10);
        let mut view = transcript_view(&chat);
        let _ = view.draw(&ctx);

        // At the bottom: heading down is at the end, heading up is not.
        assert!(view.at_scroll_end(false), "at the bottom heading down");
        assert!(!view.at_scroll_end(true), "at the bottom, not the top");

        // At the top: the reverse.
        view.scroll_to_top(&mut EventContext::new());
        let _ = view.draw(&ctx);
        assert!(view.at_scroll_end(true), "at the top heading up");
        assert!(!view.at_scroll_end(false), "at the top, not the bottom");
    }

    /// A focus step that resolves to a snap cancels an in-flight page glide, so
    /// the glide cannot keep driving the viewport away from the focused
    /// message (regression: the snap path used to leave the glide running).
    #[test]
    fn focus_snap_cancels_an_in_flight_page_glide() {
        let chat = chat_with_user_messages(6);
        let ctx = draw_ctx(40, 8);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);

        // Enter focus and settle onto the last user message.
        view.borrow_mut()
            .handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = view.borrow_mut().draw(&ctx);
        settle_scroll_anim(&view, &ctx);
        assert!(
            view.borrow().scroll_anim.is_none(),
            "settled after entering"
        );
        let cursor = view.borrow().list.borrow().cursor;

        // Page up starts a glide but the viewport has not moved yet (no tick).
        view.borrow_mut().page_up(&mut EventContext::new());
        assert!(view.borrow().scroll_anim.is_some(), "page up armed a glide");

        // End re-focuses the last message, still at rest, so it snaps. The snap
        // must cancel the page glide rather than let it scroll on.
        view.borrow_mut().scroll_to_bottom(&mut EventContext::new());
        assert!(
            view.borrow().scroll_anim.is_none(),
            "the focus snap cancelled the in-flight page glide"
        );
        assert_eq!(
            view.borrow().list.borrow().cursor,
            cursor,
            "still on the last user message"
        );
    }

    /// Focusing the message the cursor already rests on leaves the viewport
    /// where it is, also when the viewport is too short to keep the margin of
    /// context on both sides of it.
    #[test]
    fn focusing_a_message_at_rest_again_does_not_move_a_short_viewport() {
        // The last turn's response and usage row are five rows, more than
        // the margin, and a four-row bubble with both margins is ten rows.
        let chat = chat_with_user_messages(6);
        let ctx = draw_ctx(40, 8);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);
        view.borrow_mut()
            .handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = view.borrow_mut().draw(&ctx);
        settle_scroll_anim(&view, &ctx);

        view.borrow_mut().scroll_to_bottom(&mut EventContext::new());
        assert!(
            view.borrow().scroll_anim.is_none(),
            "the message is at rest, so focusing it again moves nothing"
        );
    }

    /// Where a focus step rests is a frame the same step keeps, at every
    /// viewport height around the one that fits a message with its margin of
    /// context on both sides: focusing the message again shows the same rows,
    /// and those rows include the message's top border.
    #[test]
    fn focusing_a_message_at_rest_again_shows_the_same_rows_at_any_height() {
        /// How the cursor reaches the message: stepping toward older messages
        /// from the last one, or toward newer ones from the first, which rest
        /// on opposite anchors.
        #[derive(Clone, Copy, Debug)]
        enum Approach {
            FromBelow,
            FromAbove,
        }
        // A bubble is four rows, so these run from a viewport shorter than
        // the message, through every height that fits it with less than
        // FOCUS_SCROLL_MARGIN rows on both sides, to ones that fit both.
        for height in 3..=11u16 {
            // The first, a middle and the last of six turns.
            for turn in [0u32, 3, 5] {
                for approach in [Approach::FromBelow, Approach::FromAbove] {
                    let case = format!("height {height}, turn {turn}, {approach:?}");
                    let chat = chat_with_user_messages(6);
                    let ctx = draw_ctx(40, height);
                    let view = Rc::new(RefCell::new(transcript_view(&chat)));
                    view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
                    let _ = view.borrow_mut().draw(&ctx);
                    view.borrow_mut()
                        .handle_event(&mut EventContext::new(), &Event::FocusIn);
                    let _ = view.borrow_mut().draw(&ctx);
                    settle_scroll_anim(&view, &ctx);

                    let target = user_row(turn);
                    if matches!(approach, Approach::FromAbove) {
                        view.borrow_mut().scroll_to_top(&mut EventContext::new());
                        settle_scroll_anim(&view, &ctx);
                    }
                    loop {
                        let cursor = view.borrow().list.borrow().cursor;
                        if cursor == target {
                            break;
                        }
                        let mut ec = EventContext::new();
                        if cursor > target {
                            view.borrow_mut().focus_prev_user_message(&mut ec);
                        } else {
                            view.borrow_mut().focus_next_user_message(&mut ec);
                        }
                        assert_ne!(
                            view.borrow().list.borrow().cursor,
                            cursor,
                            "{case}: the step moved the cursor"
                        );
                        settle_scroll_anim(&view, &ctx);
                    }
                    let _ = view.borrow_mut().draw(&ctx);
                    assert!(view.borrow().scroll_anim.is_none(), "{case}: at rest");
                    let at_rest = crate::test_support::rows(&view.borrow_mut().draw(&ctx));
                    assert!(
                        at_rest.iter().any(|r| r.contains('\u{250f}')),
                        "{case}: the focused message's top border is on screen: {at_rest:#?}"
                    );

                    let idx = usize::try_from(target).expect("index fits usize");
                    view.borrow_mut().focus_item(&mut EventContext::new(), idx);
                    assert!(
                        view.borrow().scroll_anim.is_none(),
                        "{case}: focusing the message again starts no glide"
                    );
                    let again = crate::test_support::rows(&view.borrow_mut().draw(&ctx));
                    assert_eq!(
                        again, at_rest,
                        "{case}: focusing the message again shows the same rows"
                    );
                }
            }
        }
    }

    /// An instant editor-mode scroll (Home) cancels an in-flight page glide, so
    /// the glide cannot drive the viewport back off the jumped-to position
    /// (regression: a page-down glide plus Home used to drift down from the
    /// top).
    #[test]
    fn instant_scroll_cancels_an_in_flight_page_glide() {
        let chat = chat_with_notices(50);
        let ctx = draw_ctx(40, 10);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);

        // Get off the bottom so a page-down glide has somewhere to go.
        view.borrow_mut().page_up(&mut EventContext::new());
        settle_scroll_anim(&view, &ctx);

        // Arm a page-down glide (viewport not moved yet), then jump to the top.
        view.borrow_mut().page_down(&mut EventContext::new());
        assert!(
            view.borrow().scroll_anim.is_some(),
            "page down armed a glide"
        );
        view.borrow_mut().scroll_to_top(&mut EventContext::new());
        assert!(
            view.borrow().scroll_anim.is_none(),
            "Home cancelled the in-flight page glide"
        );

        // Any orphaned tick must not drift the viewport back off the top.
        for _ in 0..4 {
            view.borrow_mut()
                .handle_event(&mut EventContext::new(), &Event::Tick);
            let _ = view.borrow_mut().draw(&ctx);
        }
        assert_eq!(
            view.borrow().list.borrow().scroll_top(),
            0,
            "stays pinned at the top"
        );
        assert_eq!(view.borrow().list.borrow().scroll_offset(), 0);
    }

    /// Absolute top line of a `ListView` (top item's start line plus the
    /// in-item offset), the linear measure the glide tests compare.
    fn top_line(view: &Rc<RefCell<TranscriptView>>) -> i64 {
        top_line_view(&view.borrow())
    }

    fn top_line_view(view: &TranscriptView) -> i64 {
        let list = view.list.borrow();
        let top = usize::try_from(list.scroll_top()).expect("top fits usize");
        i64::try_from(list.item_top_line(top)).expect("line fits i64")
            + i64::from(list.scroll_offset())
    }

    /// The number of top-left corner glyphs in a drawn view: one per bordered
    /// (focused) bubble.
    fn border_count(view: &mut TranscriptView, ctx: &DrawContext) -> usize {
        crate::test_support::rows(&view.draw(ctx))
            .join("\n")
            .matches('\u{250f}')
            .count()
    }

    /// Screen rows of the focused bubble's top-left (`┏`) and bottom-left (`┗`)
    /// border corners, the frame that marks the focused message.
    fn focus_border_rows(view: &Rc<RefCell<TranscriptView>>, ctx: &DrawContext) -> (usize, usize) {
        let rows = crate::test_support::rows(&view.borrow_mut().draw(ctx));
        let top = rows
            .iter()
            .position(|r| r.contains('\u{250f}'))
            .expect("a focused bubble draws a top border");
        let bottom = rows
            .iter()
            .position(|r| r.contains('\u{2517}'))
            .expect("a focused bubble draws a bottom border");
        (top, bottom)
    }

    /// Stepping up to an older message leaves `FOCUS_SCROLL_MARGIN` rows of the
    /// preceding reply above it, so the focused message never sits flush against
    /// the top edge.
    #[test]
    fn focus_step_up_leaves_context_above_the_message() {
        // Eight turns, over a viewport far shorter than the transcript so
        // stepping must scroll.
        let chat = chat_with_user_messages(8);
        let ctx = draw_ctx(40, 10);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        // The context asserted below is the previous response's usage row.
        view.borrow().display.borrow_mut().show_token_usage = true;
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);
        view.borrow_mut()
            .handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = view.borrow_mut().draw(&ctx);
        settle_scroll_anim(&view, &ctx);

        // Step up to a middle message (the fifth turn's), with content on
        // both sides.
        while view.borrow().list.borrow().cursor > user_row(4) {
            view.borrow_mut()
                .focus_prev_user_message(&mut EventContext::new());
            settle_scroll_anim(&view, &ctx);
        }
        assert_eq!(view.borrow().list.borrow().cursor, user_row(4));

        let (top, _) = focus_border_rows(&view, &ctx);
        assert_eq!(
            top,
            usize::from(FOCUS_SCROLL_MARGIN),
            "the message's top border rests FOCUS_SCROLL_MARGIN rows down",
        );
        // The rows above the border show the end of the preceding turn, its
        // response's usage row, not blank filler.
        let rows = crate::test_support::rows(&view.borrow_mut().draw(&ctx));
        assert!(
            rows[..top].iter().any(|r| r.contains("Token Usage")),
            "context above the focused message: {rows:?}",
        );
    }

    /// Stepping down to a newer message below the fold leaves
    /// `FOCUS_SCROLL_MARGIN` rows of the following reply below it, so the
    /// focused message never sits flush against the bottom edge.
    #[test]
    fn focus_step_down_leaves_context_below_the_message() {
        let chat = chat_with_user_messages(8);
        let ctx = draw_ctx(40, 10);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);
        view.borrow_mut()
            .handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = view.borrow_mut().draw(&ctx);
        settle_scroll_anim(&view, &ctx);

        // From the top, step down one message: the target sits below the fold,
        // so it rests near the bottom with context beneath it.
        view.borrow_mut().scroll_to_top(&mut EventContext::new());
        settle_scroll_anim(&view, &ctx);
        view.borrow_mut()
            .focus_next_user_message(&mut EventContext::new());
        settle_scroll_anim(&view, &ctx);
        assert_eq!(view.borrow().list.borrow().cursor, user_row(1));

        let vh = 10usize;
        let (_, bottom) = focus_border_rows(&view, &ctx);
        // The bubble is `┏`, body, `┗`, then one trailing spacer row. The
        // spacer plus FOCUS_SCROLL_MARGIN rows of the following reply sit below
        // the bottom border.
        assert_eq!(
            vh - 1 - bottom,
            usize::from(FOCUS_SCROLL_MARGIN) + 1,
            "the message's bottom leaves FOCUS_SCROLL_MARGIN rows below it",
        );
        let rows = crate::test_support::rows(&view.borrow_mut().draw(&ctx));
        assert!(
            rows[bottom + 1..].iter().any(|r| r.contains("assistant")),
            "context below the focused message: {rows:?}",
        );
    }

    /// A message taller than the viewport-minus-margin still lands fully in
    /// view when jumped to from afar: the margin is given up rather than
    /// pushing the message's bottom off-screen. The jump target is off-screen
    /// and unmeasured at planning time, so its height estimate is small and the
    /// snap must re-measure it before landing.
    #[test]
    fn focus_jump_to_a_tall_message_keeps_it_fully_visible() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        // Two notices precede the first user message, so it is not entry 0 and
        // has content above it (a top margin is allowed).
        apply(
            &chat,
            &mut host,
            AgentEvent::Notice {
                agent_id: AgentId::Main,
                text: "note A".into(),
            },
        );
        apply(
            &chat,
            &mut host,
            AgentEvent::Notice {
                agent_id: AgentId::Main,
                text: "note B".into(),
            },
        );
        // A six-line first user message (entry index 2): taller than
        // `vh - margin`, still short enough to fit the viewport.
        let tall = (0..6)
            .map(|i| format!("tall line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        apply(&chat, &mut host, user_end(&tall));
        apply(
            &chat,
            &mut host,
            assistant_message_end(text_message("reply 0")),
        );
        for i in 1..9 {
            apply(&chat, &mut host, user_end(&format!("short {i}")));
            apply(
                &chat,
                &mut host,
                assistant_message_end(text_message(&format!("reply {i}"))),
            );
        }

        let ctx = draw_ctx(48, 10);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);
        view.borrow_mut()
            .handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = view.borrow_mut().draw(&ctx);
        settle_scroll_anim(&view, &ctx);

        // Home (focus mode) jumps to the tall first user message, which is
        // off-screen and unmeasured until the glide brings it into view.
        view.borrow_mut().scroll_to_top(&mut EventContext::new());
        settle_scroll_anim(&view, &ctx);
        assert_eq!(view.borrow().list.borrow().cursor, 2);

        // Both borders are on screen (focus_border_rows panics otherwise) and
        // the message's last line shows: it is framed whole, not clipped.
        let (_, bottom) = focus_border_rows(&view, &ctx);
        assert!(bottom < 10, "the bottom border is on screen: {bottom}");
        let rows = crate::test_support::rows(&view.borrow_mut().draw(&ctx));
        assert!(
            rows.iter().any(|r| r.contains("tall line 5")),
            "the last content line is visible: {rows:?}",
        );
    }

    /// The last user message has no reply of its own beyond the fold, so
    /// stepping to it hugs the bottom rather than baring blank rows the margin
    /// would otherwise reserve.
    #[test]
    fn focus_last_message_hugs_the_bottom() {
        // A transcript whose final entry is a user message (no trailing reply),
        // so there is nothing below it to fill a bottom margin.
        let chat = empty_chat();
        let mut host = Watcher::default();
        for i in 0..8 {
            apply(&chat, &mut host, user_end(&format!("user {i}")));
            apply(
                &chat,
                &mut host,
                assistant_message_end(text_message(&format!("assistant {i}"))),
            );
        }
        apply(&chat, &mut host, user_end("last prompt"));

        let ctx = draw_ctx(40, 10);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let _ = view.borrow_mut().draw(&ctx);
        view.borrow_mut()
            .handle_event(&mut EventContext::new(), &Event::FocusIn);
        let _ = view.borrow_mut().draw(&ctx);
        settle_scroll_anim(&view, &ctx);

        // Scroll up, then step back down to the last message.
        view.borrow_mut().scroll_to_top(&mut EventContext::new());
        settle_scroll_anim(&view, &ctx);
        view.borrow_mut().scroll_to_bottom(&mut EventContext::new());
        settle_scroll_anim(&view, &ctx);

        // Only the bubble's trailing spacer sits below its bottom border: no
        // FOCUS_SCROLL_MARGIN rows are reserved, since there is nothing beyond
        // the last message to show there.
        let vh = 10usize;
        let (_, bottom) = focus_border_rows(&view, &ctx);
        assert_eq!(
            vh - 1 - bottom,
            1,
            "the last message hugs the bottom, no reserved margin below it",
        );
        let rows = crate::test_support::rows(&view.borrow_mut().draw(&ctx));
        assert!(
            rows.iter().any(|r| r.contains("last prompt")),
            "the last message is on screen: {rows:?}",
        );
    }

    /// While a thread is armed the highlight box stays on the forked-from
    /// message even though focus mode is off (the editor holds focus), and its
    /// bottom edge shows the forking hint rather than the copy / thread keys.
    /// Clearing the anchor drops the box.
    #[test]
    fn armed_fork_border_marks_the_message_without_focus_mode() {
        // Three turns ("user 0", "user 1", "user 2"); the middle one's
        // prompt is the thread target.
        let chat = chat_with_user_messages(3);
        let armed_id = {
            let chat = chat.borrow();
            let rows = chat.transcript(AgentId::Main).unwrap().entries();
            match &rows[usize::try_from(user_row(1)).unwrap()].kind {
                EntryKind::User(u) => u.message_id.clone(),
                _ => panic!("the second turn starts with its user message"),
            }
        };
        let fork_armed =
            Rc::new(RefCell::new(armed_id.map(|id| {
                crate::fork::ThreadDraft::new(aj_wire::ForkPoint::Before(id), None)
            })));
        let theme = Theme::bundled_dark_with_mode(aj_app::theme::ColorMode::Truecolor);
        // Tall viewport so the whole transcript fits and the assertions are
        // exact.
        let mut view = TranscriptView::new(
            Rc::clone(&chat),
            &theme,
            Rc::new(std::cell::Cell::new(false)),
            Rc::clone(&fork_armed),
            Rc::default(),
            Rc::new(RefCell::new(ImageStore::default())),
            Rc::default(),
        );
        let ctx = draw_ctx(48, 40);
        let rows = crate::test_support::rows(&view.draw(&ctx));
        let joined = rows.join("\n");

        assert!(!view.in_focus_mode(), "focus mode is off while branching");
        assert_eq!(
            joined.matches('\u{250f}').count(),
            1,
            "exactly the armed message is bordered: {rows:?}",
        );
        // The bordered bubble is the thread target, and its edge carries the
        // thread hint, not the focus copy / thread hint.
        let top = rows
            .iter()
            .position(|r| r.contains('\u{250f}'))
            .expect("a bordered bubble");
        assert!(
            rows[top + 1].contains("user 1"),
            "bordered message: {rows:?}"
        );
        assert!(
            joined.contains("forking  •  Esc to cancel"),
            "fork hint on the border edge: {rows:?}",
        );
        assert!(
            !joined.contains("to copy") && !joined.contains("to fork"),
            "the focus hint is replaced while branching: {rows:?}",
        );

        // Clearing the anchor drops the box.
        *fork_armed.borrow_mut() = None;
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert_eq!(
            rows.join("\n").matches('\u{250f}').count(),
            0,
            "the box drops when the thread is disarmed: {rows:?}",
        );
    }

    /// Focusing marks the newest user message with the border (and no other
    /// entry), stepping moves the border message-to-message, and leaving focus
    /// drops it. Every content cell keeps its position across these transitions.
    #[test]
    fn focus_border_marks_one_message_and_never_reflows() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        for i in 0..3 {
            apply(
                &chat,
                &mut host,
                user_end(&format!(
                    "user {i} has enough words to wrap onto another row in this viewport"
                )),
            );
            apply(
                &chat,
                &mut host,
                assistant_message_end(text_message(&format!("assistant {i}"))),
            );
        }
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(48, 40);

        // Ignore border-only rows and side strokes, not padding or coordinates.
        // This measures actual text placement rather than the fixed viewport size.
        let content_geometry = |rows: &[String]| {
            rows.iter()
                .enumerate()
                .flat_map(|(y, row)| {
                    let border_edge = row.contains('┏') || row.contains('┗');
                    row.chars().enumerate().filter_map(move |(x, ch)| {
                        (!border_edge && !ch.is_whitespace() && ch != '┃').then_some((y, x, ch))
                    })
                })
                .collect::<Vec<_>>()
        };
        let unfocused_rows = crate::test_support::rows(&view.draw(&ctx));
        for i in 0..3 {
            assert!(
                unfocused_rows
                    .iter()
                    .any(|row| row.contains(&format!("user {i}")))
            );
            assert!(
                unfocused_rows
                    .iter()
                    .any(|row| row.contains(&format!("assistant {i}")))
            );
        }
        assert!(
            unfocused_rows
                .iter()
                .filter(|row| !row.trim().is_empty())
                .count()
                > 6,
            "fixture must exercise wrapping"
        );
        let geometry = content_geometry(&unfocused_rows);
        assert_eq!(
            border_count(&mut view, &ctx),
            0,
            "no border while the editor is focused"
        );

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        let focused_rows = crate::test_support::rows(&view.draw(&ctx));
        assert_eq!(
            border_count(&mut view, &ctx),
            1,
            "exactly the focused message is bordered"
        );
        assert_eq!(
            content_geometry(&focused_rows),
            geometry,
            "focusing preserves every content cell's position",
        );
        let top = focused_rows
            .iter()
            .position(|row| row.contains('┏'))
            .unwrap();
        assert!(
            focused_rows[top + 1].contains("user 2"),
            "the newest user message is bordered: {focused_rows:?}",
        );

        // Step older (Tab / Up): the border moves to the previous user message,
        // still exactly one, still the same total height.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::UP, Modifiers::empty()));
        let stepped_rows = crate::test_support::rows(&view.draw(&ctx));
        assert_eq!(
            border_count(&mut view, &ctx),
            1,
            "still exactly one bordered message after stepping"
        );
        assert_eq!(
            content_geometry(&stepped_rows),
            geometry,
            "stepping preserves every content cell's position",
        );
        let top = stepped_rows
            .iter()
            .position(|row| row.contains('┏'))
            .unwrap();
        assert!(stepped_rows[top + 1].contains("user 1"), "{stepped_rows:?}");

        // Leaving focus drops the border.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusOut);
        assert_eq!(
            border_count(&mut view, &ctx),
            0,
            "no border after leaving focus mode"
        );
        assert_eq!(
            content_geometry(&crate::test_support::rows(&view.draw(&ctx))),
            geometry,
            "leaving focus preserves every content cell's position"
        );
    }

    /// `focused_message_text` returns the focused user message's own content
    /// while focused, and `None` otherwise.
    #[test]
    fn focused_message_text_reads_the_focused_user_message() {
        let chat = chat_with_user_messages(3);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(48, 40);
        let _ = view.draw(&ctx);

        assert_eq!(
            view.focused_message_text(),
            None,
            "no focused message while the editor is focused"
        );

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &Event::FocusIn);
        let _ = view.draw(&ctx);
        assert_eq!(
            view.focused_message_text().as_deref(),
            Some("user 2"),
            "the newest user message's content"
        );

        // Step to the previous user message and re-read.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::UP, Modifiers::empty()));
        assert_eq!(view.focused_message_text().as_deref(), Some("user 1"),);
    }

    // ---- Render cache: helpers -------------------------------------------

    fn cache_settings() -> aj_agent::events::AgentSettings {
        aj_agent::events::AgentSettings {
            context_window: 0,
            provider: "scripted".into(),
            model_id: "scripted".into(),
            thinking: "off".into(),
            thinking_display: "default".into(),
            speed: "standard".into(),
            verbosity: "default".into(),
        }
    }

    fn empty_chat() -> Rc<RefCell<ChatState>> {
        Rc::new(RefCell::new(ChatState::new(
            aj_agent::events::AgentSettings {
                context_window: 0,
                ..cache_settings()
            },
        )))
    }

    fn apply(chat: &Rc<RefCell<ChatState>>, host: &mut Watcher, sent: impl Into<Sent>) {
        let _ = host.give(&mut chat.borrow_mut(), sent);
    }

    /// A caching builder over `chat` with a fresh cache and a concrete styles
    /// instance the uncached reference reuses, so cached and uncached renders
    /// are byte-comparable.
    fn caching_builder(chat: &Rc<RefCell<ChatState>>) -> EntryBuilder {
        let styles = Rc::new(styles());
        let copy_label = Rc::new(copy_label_spans(&styles));
        let fork_label = Rc::new(fork_label_spans(&styles));
        EntryBuilder {
            activity: Rc::new(RefCell::new(FocusedTranscript::default())),
            chat: Rc::clone(chat),
            styles,
            cache: Rc::new(RefCell::new(EntryRenderCache::new())),
            focus_mode: Rc::new(std::cell::Cell::new(false)),
            fork_armed: Rc::new(RefCell::new(None)),
            copy_label,
            fork_label,
            image_store: Rc::new(RefCell::new(ImageStore::default())),

            display: Rc::default(),
        }
    }

    /// A caching builder with images enabled, sharing `store`, so a test can
    /// observe the pending recording and the transmit-driven fingerprint flip.
    fn image_builder(
        chat: &Rc<RefCell<ChatState>>,
        store: &Rc<RefCell<ImageStore>>,
    ) -> EntryBuilder {
        let styles = Rc::new(TranscriptStyles::from_theme(
            &Theme::bundled_dark_with_mode(aj_app::theme::ColorMode::Truecolor),
            TerminalCaps {
                images: true,
                ..TerminalCaps::default()
            },
        ));
        let copy_label = Rc::new(copy_label_spans(&styles));
        let fork_label = Rc::new(fork_label_spans(&styles));
        EntryBuilder {
            activity: Rc::new(RefCell::new(FocusedTranscript::default())),
            chat: Rc::clone(chat),
            styles,
            cache: Rc::new(RefCell::new(EntryRenderCache::new())),
            focus_mode: Rc::new(std::cell::Cell::new(false)),
            fork_armed: Rc::new(RefCell::new(None)),
            copy_label,
            fork_label,
            image_store: Rc::clone(store),

            display: Rc::default(),
        }
    }

    /// A chat with a single tool-result image entry on Main.
    fn chat_with_image_entry() -> Rc<RefCell<ChatState>> {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "c1", "read_file"));
        apply(
            &chat,
            &mut host,
            tool_start(AgentId::Main, "c1", "read_file"),
        );
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "c1",
                "read_file",
                ToolDetails::Image {
                    summary: "/tmp/pic.png".into(),
                    mime_type: "image/png".into(),
                    original_dimensions: (100, 80),
                    displayed_dimensions: (100, 80),
                },
            ),
        );
        chat
    }

    /// A visible untransmitted image records a pending key and draws the blank
    /// reserve; once the id lands the fingerprint flips, so the rebuild places
    /// the image rather than replaying the cached blank.
    #[test]
    fn visible_image_records_pending_and_fingerprint_flips_on_transmit() {
        let chat = chat_with_image_entry();
        let store = Rc::new(RefCell::new(ImageStore::default()));
        let builder = image_builder(&chat, &store);
        let ctx = crate::test_support::draw_ctx(60, None);

        let s1 = builder
            .item_at_idx(CALLED, 0)
            .expect("entry")
            .borrow_mut()
            .draw(&ctx);
        assert!(
            surface_rows(&s1)
                .iter()
                .flatten()
                .all(|c| c.image.is_none()),
            "no placement before the id lands",
        );
        let pending = store.borrow_mut().take_pending();
        assert_eq!(pending.len(), 1, "the visible image was recorded pending");

        let (agent, entry_id) = pending[0];
        store.borrow_mut().insert(agent, entry_id, 7);
        let s2 = builder
            .item_at_idx(CALLED, 0)
            .expect("entry")
            .borrow_mut()
            .draw(&ctx);
        let placement = surface_rows(&s2)
            .into_iter()
            .flatten()
            .find_map(|c| c.image);
        assert!(
            matches!(placement, Some(p) if p.img_id == 7),
            "the fingerprint flip rebuilds and places the image: {placement:?}",
        );
    }

    /// Caps on but `show_image_in_terminal` off: the tool image cell emits the
    /// `[image: ...]` text fallback, records no pending key, and writes no
    /// placement. The config half of the gate is load-bearing (dropping it
    /// from `resolve_image` records a pending key and draws the blank reserve
    /// instead).
    #[test]
    fn config_off_falls_back_to_text_and_records_no_pending() {
        let chat = chat_with_image_entry();
        let store = Rc::new(RefCell::new(ImageStore::default()));
        let builder = image_builder(&chat, &store);
        builder.display.borrow_mut().show_image_in_terminal = false;
        let ctx = crate::test_support::draw_ctx(60, None);

        let surface = builder
            .item_at_idx(CALLED, 0)
            .expect("entry")
            .borrow_mut()
            .draw(&ctx);

        let rows = crate::test_support::rows(&surface);
        assert!(
            rows.iter().any(|r| r.contains("[image:")),
            "text fallback shown while the config is off: {rows:?}",
        );
        assert!(
            surface_rows(&surface)
                .iter()
                .flatten()
                .all(|c| c.image.is_none()),
            "no placement while the config is off",
        );
        assert!(
            store.borrow_mut().take_pending().is_empty(),
            "no pending key recorded while the config is off",
        );
    }

    /// A tool image whose transmit gave up (`Failed`) renders the
    /// `[image: ...]` text fallback, writes no placement, and records no
    /// pending key, so the host never re-attempts it. Treating `Failed` as
    /// `Pending` in the tool cell would draw the blank reserve and redden the
    /// text assertion; recording it pending would redden the last assertion.
    #[test]
    fn failed_image_falls_back_to_text_and_records_no_pending() {
        let chat = chat_with_image_entry();
        let entry_id = chat
            .borrow()
            .transcript(AgentId::Main)
            .expect("main transcript")
            .entries()
            .iter()
            .find(|e| matches!(&e.kind, EntryKind::Tool(_)))
            .expect("tool image entry")
            .id;
        let store = Rc::new(RefCell::new(ImageStore::default()));
        store.borrow_mut().mark_failed(AgentId::Main, entry_id);
        let builder = image_builder(&chat, &store);
        let ctx = crate::test_support::draw_ctx(60, None);

        let surface = builder
            .item_at_idx(CALLED, 0)
            .expect("entry")
            .borrow_mut()
            .draw(&ctx);

        let rows = crate::test_support::rows(&surface);
        assert!(
            rows.iter().any(|r| r.contains("[image:")),
            "text fallback shown for a failed image: {rows:?}",
        );
        assert!(
            surface_rows(&surface)
                .iter()
                .flatten()
                .all(|c| c.image.is_none()),
            "no placement for a failed image",
        );
        assert!(
            store.borrow_mut().take_pending().is_empty(),
            "a failed image records no pending key",
        );
    }

    /// Toggling `show_image_in_terminal` on while the image is still pending
    /// clears the render cache wholesale, so the stale text fallback is not
    /// replayed. The per-entry fingerprint cannot catch this (the id is absent
    /// in both the disabled and pending states), so `GlobalRenderInputs`
    /// carries the toggle. Dropping `show_image_in_terminal` from
    /// `GlobalRenderInputs` replays the cached text and reddens this test.
    #[test]
    fn config_toggle_clears_cache_so_no_stale_text() {
        let chat = chat_with_image_entry();
        let theme = Theme::bundled_dark_with_mode(ColorMode::Truecolor);
        let mut view = TranscriptView::new(
            Rc::clone(&chat),
            &theme,
            Rc::new(std::cell::Cell::new(false)),
            Rc::new(RefCell::new(None)),
            Rc::default(),
            Rc::new(RefCell::new(ImageStore::default())),
            Rc::default(),
        );
        // Start with the config off so the first frame caches the text
        // fallback under this entry's key.
        view.display.borrow_mut().show_image_in_terminal = false;
        // Full mode draws the tool cell that carries the image.
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Full;
        // Caps on, so only the config gate decides.
        view.set_styles(Rc::new(TranscriptStyles::from_theme(
            &theme,
            TerminalCaps {
                images: true,
                ..TerminalCaps::default()
            },
        )));
        let ctx = draw_ctx(48, 40);

        let rows0 = crate::test_support::rows(&view.draw(&ctx));
        assert!(
            rows0.iter().any(|r| r.contains("[image:")),
            "text fallback while the config is off: {rows0:?}",
        );

        // Toggle on: the image is still untransmitted (Pending), so it draws
        // the blank reserve, not the stale text. Only the wholesale clear can
        // rebuild it, since the per-entry fingerprint did not change.
        view.display.borrow_mut().show_image_in_terminal = true;
        let rows1 = crate::test_support::rows(&view.draw(&ctx));
        assert!(
            !rows1.iter().any(|r| r.contains("[image:")),
            "no stale text after toggling images on: {rows1:?}",
        );
    }

    /// Draw entry `idx` of the active view through the caching path, the way
    /// the list does: `item_at_idx` (computes the fingerprint) then draw
    /// (hit or miss).
    fn draw_cached(builder: &EntryBuilder, idx: usize, width: u16) -> Surface {
        let widget = builder.item_at_idx(idx, 0).expect("entry present");
        widget
            .borrow_mut()
            .draw(&crate::test_support::draw_ctx(width, None))
    }

    /// Like [`draw_cached`] but with an explicit `cursor`, so a test can move
    /// focus (`item_at_idx` folds `idx == cursor` into the fingerprint).
    fn draw_cached_cursor(
        builder: &EntryBuilder,
        idx: usize,
        cursor: usize,
        width: u16,
    ) -> Surface {
        let widget = builder.item_at_idx(idx, cursor).expect("entry present");
        widget
            .borrow_mut()
            .draw(&crate::test_support::draw_ctx(width, None))
    }

    /// Draw entry `idx` of `agent` with a fresh, uncached widget: the
    /// reference a cached render must match byte-for-byte.
    fn draw_uncached(builder: &EntryBuilder, agent: AgentId, idx: usize, width: u16) -> Surface {
        let chat = builder.chat.borrow();
        let entry = &chat.transcript(agent).expect("transcript").entries()[idx];
        let mut widget = build_entry_widget(
            entry,
            &chat,
            *builder.display.borrow(),
            &builder.styles,
            None,
            ImageRender::Disabled,
        )
        .into_indented_boxed();
        widget.draw(&crate::test_support::draw_ctx(width, None))
    }

    /// Draw `idx` through the cache and assert the result matches a fresh
    /// uncached render of the same entry, proving the cached surface is not
    /// stale. Returns the cached surface.
    fn draw_and_assert_fresh(
        builder: &EntryBuilder,
        agent: AgentId,
        idx: usize,
        width: u16,
    ) -> Surface {
        let cached = draw_cached(builder, idx, width);
        let uncached = draw_uncached(builder, agent, idx, width);
        assert_same_surface(&cached, &uncached);
        cached
    }

    fn assert_same_surface(a: &Surface, b: &Surface) {
        assert_eq!(a.size, b.size, "surface sizes differ");
        assert_eq!(
            crate::test_support::flatten(a),
            crate::test_support::flatten(b),
            "composited cells differ (stale cache?)",
        );
    }

    fn misses(builder: &EntryBuilder) -> u64 {
        builder.cache.borrow().misses
    }

    fn hits(builder: &EntryBuilder) -> u64 {
        builder.cache.borrow().hits
    }

    fn text_message(text: &str) -> AssistantMessage {
        assistant_message(vec![AssistantContent::Text(TextContent {
            text: text.into(),
            text_signature: None,
        })])
    }

    fn assistant_text_delta(text: &str) -> AgentEvent {
        AgentEvent::MessageUpdate {
            agent_id: AgentId::Main,
            message: AgentMessage::wire(Message::Assistant(assistant_message(Vec::new()))),
            event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: text.into(),
                partial: text_message(text),
            },
        }
    }

    fn assistant_message_end(message: AssistantMessage) -> Sent {
        Sent::message(
            AgentId::Main,
            AgentMessage::wire(Message::Assistant(message)),
        )
    }

    /// A notice row, the cheapest entry whose fingerprint is a length proxy.
    fn notice(text: &str) -> AgentEvent {
        AgentEvent::Notice {
            agent_id: AgentId::Main,
            text: text.to_string(),
        }
    }

    fn user_end(text: &str) -> Sent {
        Sent::message(
            AgentId::Main,
            AgentMessage::wire(Message::User(aj_models::types::UserMessage::text(text))),
        )
    }

    fn task_notification_end(label: &str, outcome: TaskOutcome, body: &str) -> Sent {
        Sent::message(
            AgentId::Main,
            AgentMessage::task_notification(aj_agent::message::TaskNotification::new(
                label.into(),
                aj_agent::message::TaskNotificationKind::Bash,
                outcome,
                body.into(),
            )),
        )
    }

    fn tool_start(agent: AgentId, call_id: &str, tool: &str) -> AgentEvent {
        AgentEvent::ToolExecutionStart {
            agent_id: agent,
            call_id: call_id.into(),
            tool: tool.into(),
            args: serde_json::json!({}),
        }
    }

    /// Where the cell or the box of a call stands in a transcript that
    /// starts with the response that made it: after the response's usage
    /// row. A response that only makes calls has no row of its own.
    const CALLED: usize = 1;

    /// The entry of a completed response of `agent` that makes the one
    /// call `call_id` and says nothing. A call's start follows its
    /// response's entry.
    fn calling(agent: AgentId, call_id: &str, tool: &str) -> Sent {
        Sent::calls(agent, &[(call_id, tool, serde_json::json!({}))])
    }

    /// The entry of the result of a call that succeeded.
    fn tool_end(agent: AgentId, call_id: &str, tool: &str, result: ToolDetails) -> Sent {
        Sent::tool_result(agent, call_id, tool, &result, Vec::new(), false)
    }

    fn bash(command: &str, stdout: &str, exit: Option<i32>, task_id: Option<usize>) -> ToolDetails {
        ToolDetails::Bash {
            command: command.into(),
            stdout: stdout.into(),
            stderr: String::new(),
            exit_code: exit,
            truncated: false,
            full_output_path: None,
            stdout_truncation: None,
            stderr_truncation: None,
            task_id,
        }
    }

    // ---- Render cache: effectiveness (hits happen) -----------------------

    fn thinking(text: &str) -> AssistantContent {
        AssistantContent::Thinking(ThinkingContent {
            thinking: text.into(),
            thinking_signature: None,
            redacted: false,
        })
    }

    fn focused_view(chat: &Rc<RefCell<ChatState>>) -> TranscriptView {
        let view = transcript_view(chat);
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Focused;
        view.display.borrow_mut().show_token_usage = false;
        view
    }

    fn transcript_text(view: &mut TranscriptView, width: u16) -> String {
        crate::test_support::rows(&view.draw(&draw_ctx(width, 60))).join("\n")
    }

    fn click_activity(view: &mut TranscriptView, ctx: &DrawContext, needle: &str) {
        let rows = crate::test_support::rows(&view.draw(ctx));
        let row = i16::try_from(
            rows.iter()
                .position(|r| r.contains(needle))
                .expect("header visible"),
        )
        .unwrap();
        assert!(
            view.activity_at_point(row, 2).is_some(),
            "not a clickable header: {rows:?}"
        );
        for kind in [mouse::Type::Press, mouse::Type::Release] {
            view.handle_event(&mut EventContext::new(), &mouse(2, row, kind));
        }
    }

    #[test]
    fn focused_groups_activity_without_hiding_prose_or_notices() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, user_end("Please investigate"));
        apply(
            &chat,
            &mut host,
            assistant_message_end(assistant_message(vec![
                thinking("private reasoning"),
                AssistantContent::Text(TextContent {
                    text: "I found the cause.".into(),
                    text_signature: None,
                }),
                thinking("another thought"),
            ])),
        );
        for call in ["first", "second"] {
            apply(
                &chat,
                &mut host,
                calling(AgentId::Main, call, "custom_search"),
            );
            apply(
                &chat,
                &mut host,
                tool_start(AgentId::Main, call, "custom_search"),
            );
            apply(
                &chat,
                &mut host,
                tool_end(
                    AgentId::Main,
                    call,
                    "custom_search",
                    ToolDetails::Text {
                        summary: "Search results".into(),
                        body: "hidden results".into(),
                    },
                ),
            );
        }
        apply(&chat, &mut host, notice("Important warning"));
        apply(
            &chat,
            &mut host,
            calling(AgentId::Main, "third", "read_file"),
        );
        apply(
            &chat,
            &mut host,
            tool_start(AgentId::Main, "third", "read_file"),
        );
        apply(
            &chat,
            &mut host,
            assistant_message_end(text_message("Here is the answer.")),
        );
        let mut view = focused_view(&chat);
        let text = transcript_text(&mut view, 100);
        assert!(text.contains("Please investigate"), "{text}");
        assert!(text.contains("thinking ×1 · custom_search ×2"), "{text}");
        assert_eq!(text.matches("▸").count(), 3, "{text}");
        assert!(
            !text.contains("private reasoning") && !text.contains("hidden results"),
            "{text}"
        );
        let ordered = [
            "thinking ×1",
            "I found the cause.",
            "custom_search ×2",
            "Important warning",
            "read_file ×1",
            "Here is the answer.",
        ];
        let mut previous = 0;
        for phrase in ordered {
            let at = text.find(phrase).expect(phrase);
            assert!(at >= previous, "{phrase}: {text}");
            previous = at;
        }
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Full;
        view.display.borrow_mut().show_thinking_block = true;
        let text = transcript_text(&mut view, 100);
        assert!(
            text.contains("private reasoning") && text.contains("hidden results"),
            "{text}"
        );
        assert!(!text.contains("custom_search ×2"), "{text}");
    }

    #[test]
    fn focused_task_results_fold_in_arrival_order_without_crossing_prose_or_notices() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "launch", "bash"));
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "launch",
                "bash",
                bash("cargo test", "Launched", Some(0), None),
            ),
        );
        apply(
            &chat,
            &mut host,
            assistant_message_end(text_message("While tests run.")),
        );
        apply(
            &chat,
            &mut host,
            task_notification_end("cargo test", TaskOutcome::Succeeded, "Tests passed."),
        );
        apply(
            &chat,
            &mut host,
            calling(AgentId::Main, "read", "read_file"),
        );
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "read",
                "read_file",
                ToolDetails::Text {
                    summary: "Read complete".into(),
                    body: "Read body".into(),
                },
            ),
        );
        apply(
            &chat,
            &mut host,
            Sent::message(
                AgentId::Main,
                AgentMessage::task_notification(aj_agent::message::TaskNotification::new(
                    "Review".into(),
                    aj_agent::message::TaskNotificationKind::Agent,
                    TaskOutcome::Succeeded,
                    "Agent report.".into(),
                )),
            ),
        );
        apply(&chat, &mut host, notice("Important notice"));
        apply(
            &chat,
            &mut host,
            task_notification_end("build", TaskOutcome::Succeeded, "Build finished."),
        );
        apply(
            &chat,
            &mut host,
            assistant_message_end(text_message("Final answer.")),
        );
        let mut view = focused_view(&chat);
        let text = transcript_text(&mut view, 100);
        assert_eq!(text.matches("▸").count(), 3, "{text}");
        assert!(text.contains("▸ bash ×1"), "{text}");
        let summary = "task results ×2 · read_file ×1";
        assert!(text.contains(summary), "{text}");
        assert!(
            text.find("While tests run.").unwrap() < text.find(summary).unwrap(),
            "{text}"
        );
        assert!(
            text.find("Important notice").unwrap() < text.find("task results ×1").unwrap(),
            "{text}"
        );
        for body in [
            "Tests passed.",
            "Read body",
            "Agent report.",
            "Build finished.",
        ] {
            assert!(!text.contains(body), "{body} should be folded: {text}");
        }
        click_activity(&mut view, &draw_ctx(100, 60), summary);
        let text = transcript_text(&mut view, 100);
        let positions = ["Tests passed.", "Read body", "Agent report."]
            .map(|body| text.find(body).expect(body));
        assert!(positions.windows(2).all(|p| p[0] < p[1]), "{text}");
        assert!(
            !text.contains("Build finished."),
            "other groups stay folded: {text}"
        );
        click_activity(&mut view, &draw_ctx(100, 60), summary);
        assert!(!transcript_text(&mut view, 100).contains("Agent report."));
        for mode in [
            aj_conf::TranscriptMode::Full,
            aj_conf::TranscriptMode::Compact,
        ] {
            view.display.borrow_mut().transcript_mode = mode;
            let text = transcript_text(&mut view, 100);
            for body in ["Tests passed.", "Agent report.", "Build finished."] {
                assert!(text.contains(body), "{mode} retains notifications: {text}");
            }
        }
    }

    #[test]
    fn focused_task_outcomes_remain_visible_while_notification_bodies_are_folded() {
        for (outcome, indication) in [
            (TaskOutcome::Succeeded, None),
            // A non-zero exit is the command's answer, not a failure.
            (TaskOutcome::Failed { code: Some(1) }, None),
            (TaskOutcome::Failed { code: None }, Some("1 task failed")),
            (TaskOutcome::Killed, Some("1 task stopped")),
        ] {
            let chat = empty_chat();
            apply(
                &chat,
                &mut Watcher::default(),
                task_notification_end("cargo test", outcome, "Notification body"),
            );
            let mut view = focused_view(&chat);
            let ctx = draw_ctx(100, 20);
            let surface = view.draw(&ctx);
            let rows = crate::test_support::rows(&surface);
            let header = rows
                .iter()
                .position(|row| row.contains("▸ task results ×1"))
                .expect("notification starts an activity block");
            assert!(
                !rows.iter().any(|row| row.contains("Notification body")),
                "{rows:?}"
            );
            if let Some(indication) = indication {
                assert_eq!(
                    rows[header].trim(),
                    format!("▸ task results ×1 · {indication}"),
                    "{rows:?}"
                );
                let cells = crate::test_support::flatten(&surface);
                assert_eq!(cells[header][1].style.fg, view.styles.error.fg);
            } else {
                assert_eq!(rows[header].trim(), "▸ task results ×1");
            }
            click_activity(&mut view, &ctx, "task results ×1");
            assert!(transcript_text(&mut view, 100).contains("Notification body"));
        }
    }

    #[test]
    fn focused_mouse_folds_independently_and_body_selection_does_not_fold() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        for (call, tool, body) in [
            ("a", "read_file", "first body"),
            ("b", "edit_file", "second body"),
        ] {
            apply(&chat, &mut host, calling(AgentId::Main, call, tool));
            apply(&chat, &mut host, tool_start(AgentId::Main, call, tool));
            apply(
                &chat,
                &mut host,
                tool_end(
                    AgentId::Main,
                    call,
                    tool,
                    ToolDetails::Text {
                        summary: "Result".into(),
                        body: body.into(),
                    },
                ),
            );
            apply(
                &chat,
                &mut host,
                assistant_message_end(text_message("Visible prose")),
            );
        }
        let mut view = focused_view(&chat);
        let ctx = draw_ctx(80, 60);
        click_activity(&mut view, &ctx, "read_file ×1");
        let text = transcript_text(&mut view, 80);
        assert!(
            text.contains("first body") && !text.contains("second body"),
            "{text}"
        );
        let rows = crate::test_support::rows(&view.draw(&ctx));
        let row =
            i16::try_from(rows.iter().position(|r| r.contains("first body")).unwrap()).unwrap();
        for (col, kind) in [
            (2, mouse::Type::Press),
            (7, mouse::Type::Drag),
            (7, mouse::Type::Release),
        ] {
            view.handle_event(&mut EventContext::new(), &mouse(col, row, kind));
        }
        assert!(
            !crate::toasts::toast_texts(&view.toasts).is_empty(),
            "drag copies visible activity text"
        );
        assert!(transcript_text(&mut view, 80).contains("first body"));
        click_activity(&mut view, &ctx, "read_file ×1");
        assert!(!transcript_text(&mut view, 80).contains("first body"));
        click_activity(&mut view, &ctx, "edit_file ×1");
        let text = transcript_text(&mut view, 80);
        assert!(
            !text.contains("first body") && text.contains("second body"),
            "{text}"
        );
    }

    #[test]
    fn focused_selection_copies_visible_rows_without_hidden_entry_separators() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(
            &chat,
            &mut host,
            assistant_message_end(text_message("Before")),
        );
        for i in 0..50 {
            apply(
                &chat,
                &mut host,
                calling(AgentId::Main, &format!("call-{i}"), "read_file"),
            );
            apply(
                &chat,
                &mut host,
                tool_end(
                    AgentId::Main,
                    &format!("call-{i}"),
                    "read_file",
                    ToolDetails::Text {
                        summary: "Hidden result".into(),
                        body: "Hidden body".into(),
                    },
                ),
            );
        }
        apply(
            &chat,
            &mut host,
            assistant_message_end(text_message("After")),
        );
        let mut view = focused_view(&chat);
        let rows = crate::test_support::rows(&view.draw(&draw_ctx(80, 12)));
        let start = i16::try_from(rows.iter().position(|r| r.contains("Before")).unwrap()).unwrap();
        let end = i16::try_from(rows.iter().position(|r| r.contains("After")).unwrap()).unwrap();
        assert_eq!(rows.iter().filter(|r| !r.is_empty()).count(), 3, "{rows:?}");
        view.handle_event(
            &mut EventContext::new(),
            &mouse(1, start, mouse::Type::Press),
        );
        view.handle_event(&mut EventContext::new(), &mouse(6, end, mouse::Type::Drag));
        let mut events = EventContext::new();
        view.handle_event(&mut events, &mouse(6, end, mouse::Type::Release));
        let copied = events.cmds.iter().find_map(|command| match command {
            vaxis::vxfw::Command::CopyToClipboard(text) => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(copied, Some("Before\n\n▸ read_file ×50\n\nAfter"));
    }

    #[test]
    fn focused_expansion_keeps_the_readers_position_when_activity_grows() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(
            &chat,
            &mut host,
            calling(AgentId::Main, "first", "read_file"),
        );
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "first",
                "read_file",
                ToolDetails::Text {
                    summary: "Result".into(),
                    body: "Keep reading here".into(),
                },
            ),
        );
        let mut view = focused_view(&chat);
        let ctx = draw_ctx(80, 20);
        click_activity(&mut view, &ctx, "read_file ×1");
        let text = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(text.contains("Keep reading here"), "{text}");
        for i in 0..30 {
            apply(
                &chat,
                &mut host,
                calling(AgentId::Main, &format!("next-{i}"), "read_file"),
            );
            apply(
                &chat,
                &mut host,
                tool_end(
                    AgentId::Main,
                    &format!("next-{i}"),
                    "read_file",
                    ToolDetails::Text {
                        summary: "Result".into(),
                        body: format!("More output {i}"),
                    },
                ),
            );
        }
        let text = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(
            text.contains("Keep reading here") && text.contains("▾ read_file ×31"),
            "{text}"
        );
        view.resume_follow_tail();
        let text = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(
            text.contains("More output 29") && !text.contains("Keep reading here"),
            "{text}"
        );
    }

    #[test]
    fn focused_live_counts_failures_and_background_status_update_in_place() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "a", "bash"));
        apply(&chat, &mut host, tool_start(AgentId::Main, "a", "bash"));
        let mut view = focused_view(&chat);
        assert!(transcript_text(&mut view, 100).contains("bash ×1 · running: bash"));
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "a",
                "bash",
                bash("false", "bad output", Some(1), None),
            ),
        );
        apply(&chat, &mut host, calling(AgentId::Main, "b", "bash"));
        apply(&chat, &mut host, tool_start(AgentId::Main, "b", "bash"));
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "b",
                "bash",
                bash("true", "good output", Some(0), None),
            ),
        );
        // A call that did not work (here a timeout) is a failure. The
        // completed `false` above exited 1, which is its answer, not one.
        apply(&chat, &mut host, calling(AgentId::Main, "t", "bash"));
        apply(&chat, &mut host, tool_start(AgentId::Main, "t", "bash"));
        apply(
            &chat,
            &mut host,
            Sent::tool_result(
                AgentId::Main,
                "t",
                "bash",
                &bash("sleep 999", "", None, None),
                Vec::new(),
                true,
            ),
        );
        let header = |text: &str| {
            text.lines()
                .find(|line| line.contains("bash ×"))
                .expect("activity header")
                .trim()
                .to_owned()
        };
        let text = transcript_text(&mut view, 100);
        assert_eq!(header(&text), "▸ bash ×3 · 1 failed", "{text}");
        click_activity(&mut view, &draw_ctx(100, 60), "bash ×3");
        apply(&chat, &mut host, calling(AgentId::Main, "c", "bash"));
        apply(&chat, &mut host, tool_start(AgentId::Main, "c", "bash"));
        apply(
            &chat,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 7,
                call_id: "c".into(),
                kind: aj_agent::tool::TaskKind::Bash {
                    command: "cargo test".into(),
                },
                label: "cargo test".into(),
            },
        );
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "c",
                "bash",
                bash("cargo test", "launched", None, Some(7)),
            ),
        );
        apply(
            &chat,
            &mut host,
            assistant_message_end(text_message("Tests are running.")),
        );
        let text = transcript_text(&mut view, 120);
        assert_eq!(
            header(&text),
            "▾ bash ×4 · 1 failed · running: bash (cargo test)",
            "{text}"
        );
        assert!(
            text.contains("bad output") && text.contains("Tests are running."),
            "{text}"
        );
        apply(
            &chat,
            &mut host,
            AgentEvent::TaskEnd {
                agent_id: AgentId::Main,
                task_id: 7,
                call_id: "c".into(),
                label: "cargo test".into(),
                status: TaskStatus::Exited(Some(1)),
            },
        );
        let text = transcript_text(&mut view, 120);
        assert_eq!(header(&text), "▾ bash ×4 · 1 failed", "{text}");
    }

    #[test]
    fn focused_running_summary_hides_script_wrappers_and_keeps_details_on_expand() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "script", "exec"));
        apply(
            &chat,
            &mut host,
            tool_start(AgentId::Main, "script", "exec"),
        );
        apply(
            &chat,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 7,
                call_id: "script".into(),
                kind: aj_agent::tool::TaskKind::CodeMode {
                    cell_id: "long-cell-identifier".into(),
                },
                label: "Code Mode cell long-cell-identifier (open until collected)".into(),
            },
        );
        let mut view = focused_view(&chat);
        let text = transcript_text(&mut view, 100);
        assert!(text.contains("exec ×1 · running: script"), "{text}");
        assert!(!text.contains("long-cell-identifier"), "{text}");
        apply(
            &chat,
            &mut host,
            Sent::calls(
                AgentId::Main,
                &[(
                    "collect",
                    "wait",
                    serde_json::json!({"cell_id": "long-cell-identifier"}),
                )],
            ),
        );
        let text = transcript_text(&mut view, 100);
        assert!(
            text.contains("exec ×1 · wait ×1 · running: script"),
            "{text}"
        );
        assert!(!text.contains("+1 more"), "{text}");
        let command = "echo full-command-details-not-for-the-summary";
        let calls: Vec<_> = ["a", "b", "c"]
            .into_iter()
            .map(|id| {
                (
                    id,
                    "bash",
                    serde_json::json!({"command": command, "description": "Check the build"}),
                )
            })
            .collect();
        apply(&chat, &mut host, Sent::calls(AgentId::Main, &calls));
        let text = transcript_text(&mut view, 100);
        assert!(
            text.contains(
                "▸ exec ×1 · wait ×1 · bash ×3 · running: bash (Check the build) +2 more"
            ),
            "{text}"
        );
        assert!(
            !text.contains(command) && !text.contains("running: script"),
            "{text}"
        );
        click_activity(&mut view, &draw_ctx(100, 60), "exec ×1");
        let text = transcript_text(&mut view, 100);
        assert!(text.contains(command), "{text}");
        for id in ["a", "b", "c"] {
            apply(
                &chat,
                &mut host,
                tool_end(
                    AgentId::Main,
                    id,
                    "bash",
                    bash(command, "done", Some(0), None),
                ),
            );
        }
        let text = transcript_text(&mut view, 100);
        assert!(text.contains("running: script"), "{text}");
    }

    #[test]
    fn focused_running_summary_fits_resizes_and_falls_back_from_empty_descriptions() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        let command = format!("cargo test {}", "界e\u{301}👩‍💻".repeat(60));
        apply(
            &chat,
            &mut host,
            Sent::calls(
                AgentId::Main,
                &[
                    (
                        "a",
                        "bash",
                        serde_json::json!({"command": command, "description": " \n "}),
                    ),
                    (
                        "b",
                        "bash",
                        serde_json::json!({"command": "second command"}),
                    ),
                ],
            ),
        );
        let mut view = focused_view(&chat);
        for width in [100, 60, 40, 100] {
            let text = transcript_text(&mut view, width);
            let lines: Vec<_> = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect();
            assert_eq!(lines.len(), 1, "width {width}: {text}");
            if width == 40 {
                assert_eq!(lines[0].trim(), "▸ bash ×2 · running: bash (c…) +1 more");
            } else {
                assert!(lines[0].contains("running: bash (cargo test"), "{text}");
            }
            assert!(lines[0].ends_with("…) +1 more"), "{text}");
        }
        let text = transcript_text(&mut view, 36);
        assert_eq!(text.trim(), "▸ bash ×2 · running: bash +1 more");
        view.activity.borrow_mut().navigate(0, true);
        let text = transcript_text(&mut view, 100);
        assert!(text.contains("…) +1 more · Enter to toggle"), "{text}");
    }

    #[test]
    fn focused_subagent_summary_uses_call_description_not_assignment() {
        for tool in ["agent", "oracle"] {
            let chat = empty_chat();
            let mut host = Watcher::default();
            apply(
                &chat,
                &mut host,
                Sent::calls(
                    AgentId::Main,
                    &[(
                        "delegate",
                        tool,
                        serde_json::json!({"task": "Full assignment kept in the expanded box", "description": "Review the changes"}),
                    )],
                ),
            );
            apply(
                &chat,
                &mut host,
                Sent::spawn(
                    AgentId::Sub(0),
                    "delegate",
                    SpawnOf {
                        task: "Full assignment kept in the expanded box".into(),
                        tool_name: tool.into(),
                        background: false,
                        settings: cache_settings(),
                    },
                ),
            );
            let mut view = focused_view(&chat);
            let text = transcript_text(&mut view, 100);
            assert!(
                text.contains(&format!("{tool} ×1 · running: {tool} (Review the changes)")),
                "{text}"
            );
            assert!(!text.contains("Full assignment"), "{text}");
            click_activity(&mut view, &draw_ctx(100, 60), &format!("{tool} ×1"));
            let text = transcript_text(&mut view, 100);
            assert!(
                text.contains("Full assignment kept in the expanded box"),
                "{text}"
            );
        }
    }

    #[test]
    fn focused_keyboard_navigation_and_expand_all_reveal_activity() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, user_end("Question"));
        apply(
            &chat,
            &mut host,
            assistant_message_end(assistant_message(vec![thinking("Reasoning")])),
        );
        apply(&chat, &mut host, calling(AgentId::Main, "a", "read_file"));
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "a",
                "read_file",
                ToolDetails::Text {
                    summary: "Result".into(),
                    body: "The body".into(),
                },
            ),
        );
        let mut view = focused_view(&chat);
        transcript_text(&mut view, 80);
        view.handle_event(&mut EventContext::new(), &Event::FocusIn);
        for code in [u32::from(']'), Key::ENTER] {
            view.handle_event(
                &mut EventContext::new(),
                &Event::KeyPress(Key {
                    codepoint: code,
                    ..Key::default()
                }),
            );
            transcript_text(&mut view, 80);
        }
        let text = transcript_text(&mut view, 80);
        assert!(
            text.contains("▾ thinking ×1 · read_file ×1") && text.contains("The body"),
            "{text}"
        );
        view.handle_event(
            &mut EventContext::new(),
            &Event::KeyPress(Key {
                codepoint: Key::ENTER,
                ..Key::default()
            }),
        );
        assert!(!transcript_text(&mut view, 80).contains("The body"));
        view.display.borrow_mut().tools_expanded = true;
        assert!(transcript_text(&mut view, 80).contains("The body"));
    }

    #[test]
    fn focused_streaming_thinking_counts_blocks_and_reveals_text_immediately() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        let mut view = focused_view(&chat);
        let message = AgentMessage::wire(Message::Assistant(assistant_message(Vec::new())));
        for contents in [
            vec![thinking("one")],
            vec![thinking("one growing")],
            vec![
                thinking("one growing"),
                AssistantContent::Text(TextContent {
                    text: "Visible immediately".into(),
                    text_signature: None,
                }),
            ],
        ] {
            apply(
                &chat,
                &mut host,
                AgentEvent::MessageUpdate {
                    agent_id: AgentId::Main,
                    message: message.clone(),
                    event: AssistantMessageEvent::ThinkingDelta {
                        content_index: 0,
                        delta: String::new(),
                        partial: assistant_message(contents),
                    },
                },
            );
            let text = transcript_text(&mut view, 35);
            assert_eq!(text.matches("thinking ×1").count(), 1, "{text}");
            assert!(
                !text.contains("thinking ×2") && !text.contains("one growing"),
                "{text}"
            );
        }
        let text = transcript_text(&mut view, 35);
        assert!(text.contains("Visible immediately"), "{text}");
        assert!(!text.contains("running: thinking"), "{text}");
        click_activity(&mut view, &draw_ctx(35, 60), "thinking ×1");
        view.display.borrow_mut().show_thinking_block = true;
        let text = transcript_text(&mut view, 35);
        assert!(
            text.contains("one growing") && text.contains("Visible immediately"),
            "{text}"
        );
    }

    #[test]
    fn focused_keyboard_reaches_groups_inside_a_long_assistant_message() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, user_end("Question"));
        apply(
            &chat,
            &mut host,
            assistant_message_end(assistant_message(vec![
                thinking("first"),
                AssistantContent::Text(TextContent {
                    text: "A paragraph.\n\n".repeat(30),
                    text_signature: None,
                }),
                thinking("second"),
            ])),
        );
        let mut view = focused_view(&chat);
        let ctx = draw_ctx(60, 12);
        view.draw(&ctx);
        view.handle_event(&mut EventContext::new(), &Event::FocusIn);
        for _ in 0..2 {
            view.handle_event(
                &mut EventContext::new(),
                &Event::KeyPress(Key {
                    codepoint: u32::from(']'),
                    ..Key::default()
                }),
            );
            let text = crate::test_support::rows(&view.draw(&ctx)).join("\n");
            assert!(
                text.contains("Enter to toggle"),
                "selected group must be visible: {text}"
            );
        }
        view.display.borrow_mut().show_thinking_block = true;
        view.handle_event(
            &mut EventContext::new(),
            &Event::KeyPress(Key {
                codepoint: Key::ENTER,
                ..Key::default()
            }),
        );
        let text = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(
            text.contains("Thinking: second") && !text.contains("Thinking: first"),
            "{text}"
        );
    }

    #[test]
    fn focused_subagent_summary_folds_without_observing_and_body_still_observes() {
        let chat = empty_chat();
        spawn_sub(&chat, &mut Watcher::default());
        let mut view = focused_view(&chat);
        let observed = Rc::new(std::cell::Cell::new(None));
        let record = Rc::clone(&observed);
        view.set_on_observe_agent(Box::new(move |agent| record.set(Some(agent))));
        let ctx = draw_ctx(80, 30);
        click_activity(&mut view, &ctx, "agent ×1");
        assert_eq!(observed.get(), None, "header unfolds rather than observing");
        view.draw(&ctx);
        let row = i16::try_from(
            view.agent_hit_rows
                .iter()
                .position(|id| *id == Some(AgentId::Sub(0)))
                .expect("expanded box is clickable"),
        )
        .unwrap();
        for kind in [mouse::Type::Press, mouse::Type::Release] {
            view.handle_event(&mut EventContext::new(), &mouse(2, row, kind));
        }
        assert_eq!(observed.get(), Some(AgentId::Sub(0)));
    }

    #[test]
    fn focused_images_are_transmitted_and_placed_only_when_revealed() {
        let chat = chat_with_image_entry();
        let mut view = transcript_view(&chat);
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Focused;
        view.set_styles(Rc::new(TranscriptStyles::from_theme(
            &Theme::bundled_dark_with_mode(aj_app::theme::ColorMode::Truecolor),
            TerminalCaps {
                images: true,
                ..TerminalCaps::default()
            },
        )));
        let ctx = draw_ctx(80, 30);
        view.draw(&ctx);
        assert!(view.image_store.borrow_mut().take_pending().is_empty());
        click_activity(&mut view, &ctx, "read_file ×1");
        view.draw(&ctx);
        let pending = view.image_store.borrow_mut().take_pending();
        assert_eq!(pending.len(), 1, "revealed image requests transmission");
        view.image_store
            .borrow_mut()
            .insert(pending[0].0, pending[0].1, 7);
        let surface = view.draw(&ctx);
        assert!(
            surface_rows(&surface)
                .iter()
                .flatten()
                .any(|cell| cell.image.is_some_and(|image| image.img_id == 7))
        );
        click_activity(&mut view, &ctx, "read_file ×1");
        let surface = view.draw(&ctx);
        assert!(
            surface_rows(&surface)
                .iter()
                .flatten()
                .all(|cell| cell.image.is_none())
        );
    }

    /// Rendering an unchanged transcript twice records HITS on the second
    /// pass and no new misses, so the cache actually elides work.
    #[test]
    fn unchanged_transcript_hits_on_the_second_pass() {
        let chat = chat_with_notices(4);
        let builder = caching_builder(&chat);
        for i in 0..4 {
            draw_cached(&builder, i, 80);
        }
        let misses_after_first = misses(&builder);
        let hits_after_first = hits(&builder);
        assert_eq!(misses_after_first, 4, "first pass is all misses");
        for i in 0..4 {
            draw_cached(&builder, i, 80);
        }
        assert_eq!(misses(&builder), misses_after_first, "no new misses");
        assert_eq!(hits(&builder), hits_after_first + 4, "second pass all hits");
    }

    /// A width change is a per-slot miss even when the fingerprint is
    /// unchanged, and the re-rendered surface matches a fresh uncached draw
    /// at the new width.
    #[test]
    fn width_change_forces_a_per_slot_miss() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "c1", "bash"));
        apply(&chat, &mut host, tool_start(AgentId::Main, "c1", "bash"));
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "c1",
                "bash",
                bash("echo hi", "hi\n", Some(0), None),
            ),
        );
        let builder = caching_builder(&chat);
        draw_cached(&builder, CALLED, 80);
        draw_cached(&builder, CALLED, 80);
        assert_eq!(misses(&builder), 1, "same width hits");
        assert_eq!(hits(&builder), 1);
        let narrow = draw_and_assert_fresh(&builder, AgentId::Main, CALLED, 40);
        assert_eq!(misses(&builder), 2, "width change missed");
        assert_eq!(
            usize::from(narrow.size.width),
            40,
            "re-rendered at the new width"
        );
    }

    // ---- Render cache: per-kind no-stale ---------------------------------

    #[test]
    fn same_length_diff_update_renders_the_new_content() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "c1", "edit"));
        apply(&chat, &mut host, tool_start(AgentId::Main, "c1", "edit"));
        let update = |before, after| AgentEvent::ToolExecutionUpdate {
            agent_id: AgentId::Main,
            call_id: "c1".into(),
            tool: "edit".into(),
            args: serde_json::json!({}),
            partial: ToolDetails::Diff(DiffDetails::new("x.txt", before, after)),
            content: Vec::new().into(),
        };
        let mut view = transcript_view(&chat);
        // Full mode draws the tool cell and its diff. Focused folds it away.
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Full;
        let ctx = draw_ctx(80, 24);
        let first_diff = ("old\n", "new\n");
        let second_diff = ("bad\n", "yay\n");
        assert_eq!(first_diff.0.len(), second_diff.0.len());
        assert_eq!(first_diff.1.len(), second_diff.1.len());
        apply(&chat, &mut host, update(first_diff.0, first_diff.1));
        let _ = view.draw(&ctx);
        let first = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(first.contains("old") && first.contains("new"), "{first}");
        assert!(view.cache.borrow().hits > 0, "diff surface warmed");
        let id = entry_id(&chat, CALLED);

        apply(&chat, &mut host, update(second_diff.0, second_diff.1));
        assert_eq!(entry_id(&chat, CALLED), id, "update the warmed entry");
        let after = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(after.contains("bad") && after.contains("yay"), "{after}");
        assert!(!after.contains("old") && !after.contains("new"), "{after}");
    }

    /// Assistant text growth changes the fingerprint, so the second render
    /// misses and matches a fresh uncached draw of the grown message.
    #[test]
    fn assistant_text_delta_growth_is_not_stale() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, assistant_text_delta("Hel"));
        let builder = caching_builder(&chat);
        let first = draw_and_assert_fresh(&builder, AgentId::Main, 0, 80);

        apply(&chat, &mut host, assistant_text_delta("Hello world"));
        let grown = draw_and_assert_fresh(&builder, AgentId::Main, 0, 80);
        assert_eq!(misses(&builder), 2, "growth forced a rebuild");
        assert_ne!(
            crate::test_support::flatten(&first),
            crate::test_support::flatten(&grown),
            "the render actually changed",
        );
        assert!(
            crate::test_support::rows(&grown)
                .join("\n")
                .contains("Hello world"),
            "grown text rendered",
        );
    }

    /// A tool cell walking pending -> details -> done stays fresh at each
    /// step (status, details presence, and payload all ride the fingerprint).
    #[test]
    fn tool_pending_details_done_is_not_stale() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "c1", "bash"));
        apply(&chat, &mut host, tool_start(AgentId::Main, "c1", "bash"));
        let builder = caching_builder(&chat);
        // Pending: header only, no body.
        draw_and_assert_fresh(&builder, AgentId::Main, CALLED, 60);
        // Done with a result body.
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "c1",
                "bash",
                bash("echo hi", "hi\n", Some(0), None),
            ),
        );
        let done = draw_and_assert_fresh(&builder, AgentId::Main, CALLED, 60);
        assert_eq!(misses(&builder), 2, "details+status change rebuilt");
        assert!(
            crate::test_support::rows(&done)
                .join("\n")
                .contains("[exit 0]"),
            "result body rendered",
        );
    }

    /// Streaming bash stdout growth (the size proxy) changes the fingerprint,
    /// so the grown output is not served stale.
    #[test]
    fn tool_streaming_output_growth_is_not_stale() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "c1", "bash"));
        apply(&chat, &mut host, tool_start(AgentId::Main, "c1", "bash"));
        let update = |stdout: &str| AgentEvent::ToolExecutionUpdate {
            agent_id: AgentId::Main,
            call_id: "c1".into(),
            tool: "bash".into(),
            args: serde_json::json!({}),
            partial: bash("run", stdout, None, None),
            content: Vec::new().into(),
        };
        apply(&chat, &mut host, update("line 1\n"));
        let builder = caching_builder(&chat);
        let first = draw_and_assert_fresh(&builder, AgentId::Main, CALLED, 60);

        // The snapshot grows while the call is still running.
        apply(&chat, &mut host, update("line 1\nline 2\nline 3\n"));
        let grown = draw_and_assert_fresh(&builder, AgentId::Main, CALLED, 60);
        assert_eq!(misses(&builder), 2, "output growth rebuilt");
        assert_ne!(
            crate::test_support::flatten(&first),
            crate::test_support::flatten(&grown),
            "the render actually changed",
        );
    }

    #[test]
    fn inherited_task_badge_ignores_a_reused_task_number() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "original", "bash"));
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "original",
                "bash",
                bash("sleep 1", "", None, Some(1)),
            ),
        );
        let builder = caching_builder(&chat);
        let before = draw_and_assert_fresh(&builder, AgentId::Main, CALLED, 60);
        assert!(
            crate::test_support::rows(&before)
                .join("\n")
                .contains("[task #1]")
        );

        apply(&chat, &mut host, calling(AgentId::Main, "fork", "bash"));
        apply(
            &chat,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "fork".into(),
                kind: TaskKind::Bash {
                    command: "sleep 2".into(),
                },
                label: "sleep 2".into(),
            },
        );
        apply(
            &chat,
            &mut host,
            AgentEvent::TaskEnd {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "fork".into(),
                status: TaskStatus::Killed,
                label: "sleep 2".into(),
            },
        );
        let after = draw_and_assert_fresh(&builder, AgentId::Main, CALLED, 60);
        assert_eq!(
            crate::test_support::rows(&before),
            crate::test_support::rows(&after)
        );
        assert_eq!(
            misses(&builder),
            1,
            "an unrelated task cannot invalidate this cell"
        );
    }

    /// A background task's terminal status changes the cell's badge and tint,
    /// which the fingerprint tracks through the task-status field.
    #[test]
    fn tool_task_status_change_is_not_stale() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, calling(AgentId::Main, "c1", "bash"));
        apply(&chat, &mut host, tool_start(AgentId::Main, "c1", "bash"));
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "c1",
                "bash",
                bash("sleep 1", "", None, Some(1)),
            ),
        );
        apply(
            &chat,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c1".into(),
                kind: TaskKind::Bash {
                    command: "sleep 1".into(),
                },
                label: "sleep 1".into(),
            },
        );
        let builder = caching_builder(&chat);
        let running = draw_and_assert_fresh(&builder, AgentId::Main, CALLED, 60);
        assert!(
            crate::test_support::rows(&running)
                .join("\n")
                .contains("[task #1]"),
            "running badge",
        );

        apply(
            &chat,
            &mut host,
            AgentEvent::TaskEnd {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c1".into(),
                status: TaskStatus::Exited(Some(0)),
                label: "sleep 1".into(),
            },
        );
        let done = draw_and_assert_fresh(&builder, AgentId::Main, CALLED, 60);
        assert_eq!(misses(&builder), 2, "task status change rebuilt");
        assert!(
            crate::test_support::rows(&done)
                .join("\n")
                .contains("exited 0"),
            "terminal badge rendered: {:?}",
            crate::test_support::rows(&done),
        );
    }

    /// A user entry renders through the cache and hits when unchanged.
    #[test]
    fn user_entry_hits_when_unchanged() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(
            &chat,
            &mut host,
            Sent::message(
                AgentId::Main,
                AgentMessage::wire(Message::User(aj_models::types::UserMessage::text(
                    "hi there",
                ))),
            ),
        );
        let builder = caching_builder(&chat);
        draw_and_assert_fresh(&builder, AgentId::Main, 0, 60);
        draw_cached(&builder, 0, 60);
        assert_eq!(misses(&builder), 1, "second draw hit");
        assert_eq!(hits(&builder), 1);
    }

    /// Moving focus re-renders exactly the entry gaining and the entry losing
    /// the border, and leaves the rest cache hits, because `focused` is folded
    /// into the fingerprint.
    #[test]
    fn moving_focus_rerenders_only_the_two_affected_user_entries() {
        // Two turns: a prompt, the response and its usage row each.
        let chat = chat_with_user_messages(2);
        let builder = caching_builder(&chat);
        builder.focus_mode.set(true);
        let width = 60;
        let row = |turn| usize::try_from(user_row(turn)).expect("a row index");
        let (first, last) = (row(0), row(1));

        // First pass with the cursor on the last user message: every entry
        // is a fresh build.
        for idx in 0..6 {
            draw_cached_cursor(&builder, idx, last, width);
        }
        assert_eq!(misses(&builder), 6, "first pass builds every entry");
        assert_eq!(hits(&builder), 0);

        // Move focus to the first user message: only the two user entries
        // change border state. The responses and usage rows are unaffected.
        for idx in 0..6 {
            draw_cached_cursor(&builder, idx, first, width);
        }
        assert_eq!(misses(&builder), 8, "only the two user entries rebuilt");
        assert_eq!(hits(&builder), 4, "the responses and usage rows hit");
    }

    // ---- Render cache: sub-agent box -------------------------------------

    /// Spawn a sub-agent with one assistant line in its child transcript, and
    /// return the (Main) index of the box entry (always 0 here).
    fn spawn_sub(chat: &Rc<RefCell<ChatState>>, host: &mut Watcher) {
        spawn_sub_id(chat, host, 0);
    }

    fn spawn_sub_id(chat: &Rc<RefCell<ChatState>>, host: &mut Watcher, child: usize) {
        let start = SpawnOf {
            task: if child == 0 {
                "scout the code".into()
            } else {
                format!("scout the code as agent {child}")
            },
            tool_name: "agent".into(),
            background: false,
            settings: cache_settings(),
        };
        host.delegate(&mut chat.borrow_mut(), AgentId::Sub(child), start);
        apply(
            chat,
            host,
            Sent::message(
                AgentId::Sub(child),
                AgentMessage::wire(Message::Assistant(text_message("starting"))),
            ),
        );
    }

    /// A `Running` box bypasses the render cache: it rebuilds on every draw
    /// (its glyph animates on the wall-clock), so it never records a hit and
    /// always reflects the latest live activity. The box keys on its own
    /// metadata, not a child fold.
    #[test]
    fn running_box_bypasses_cache_and_reflects_activity() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        spawn_sub(&chat, &mut host);
        let builder = caching_builder(&chat);
        // Two unchanged draws: a cached entry would hit the second time, but a
        // Running box bypasses the cache and never populates it. We draw
        // through the cache path directly rather than compare against a fresh
        // render, because a bypass box has no cached surface to go stale (and
        // its wall-clock glyph would differ between two builds anyway).
        let first = draw_cached(&builder, CALLED, 70);
        let _ = draw_cached(&builder, CALLED, 70);
        assert_eq!(hits(&builder), 0, "a running box never hits the cache");
        assert_eq!(misses(&builder), 0, "and never populates it");

        apply(&chat, &mut host, calling(AgentId::Sub(0), "c1", "grep"));
        apply(&chat, &mut host, tool_start(AgentId::Sub(0), "c1", "grep"));
        let after = draw_cached(&builder, CALLED, 70);
        assert_ne!(
            crate::test_support::flatten(&first),
            crate::test_support::flatten(&after),
            "the running body changed",
        );
        assert!(
            crate::test_support::rows(&after)
                .join("\n")
                .contains("grep"),
            "the box shows the new latest activity: {:?}",
            crate::test_support::rows(&after),
        );
    }

    /// A live conclusion update (a fresh assistant `MessageEnd` on the still
    /// running sub) refreshes the box's latest-activity line, and because the
    /// box bypasses the cache the next draw reflects it.
    #[test]
    fn running_box_reflects_a_conclusion_update() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        spawn_sub(&chat, &mut host);
        let builder = caching_builder(&chat);
        let first = draw_cached(&builder, CALLED, 70);

        apply(
            &chat,
            &mut host,
            Sent::message(
                AgentId::Sub(0),
                AgentMessage::wire(Message::Assistant(text_message(
                    "starting the investigation now",
                ))),
            ),
        );
        let grown = draw_cached(&builder, CALLED, 70);
        assert_ne!(
            crate::test_support::flatten(&first),
            crate::test_support::flatten(&grown),
            "the box render actually changed",
        );
    }

    /// A concluded (`Done`) box is cacheable, unlike a `Running` one: it reads
    /// no wall-clock, so a redraw with no metadata change hits the cache. This
    /// guards the `status == Running` guard on the bypass predicate: widening
    /// it would rebuild every concluded box each frame.
    #[test]
    fn done_box_is_cached() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        spawn_sub(&chat, &mut host);
        apply(
            &chat,
            &mut host,
            Sent::run_end(
                AgentId::Sub(0),
                "all done",
                aj_agent::events::SubAgentConclusion::Completed,
            ),
        );
        apply(
            &chat,
            &mut host,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Sub(0),
                assignment_pending: false,
                waiting: false,
            },
        );
        let builder = caching_builder(&chat);
        let _ = draw_cached(&builder, CALLED, 60);
        let _ = draw_cached(&builder, CALLED, 60);
        assert!(hits(&builder) > 0, "a Done box hits the cache on redraw");
    }

    /// A `Running` box reads no child transcript, so child-only changes (a
    /// notice appended to the child, a background task's terminal badge flip)
    /// never appear in the box. This is the metadata decoupling that lets a
    /// resumed sub-agent's transcript stay unmaterialized behind the box. The
    /// running box also bypasses the render cache, so it records no hits.
    #[test]
    fn running_box_ignores_child_only_changes() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        let start = SpawnOf {
            task: "scout".into(),
            tool_name: "agent".into(),
            background: false,
            settings: cache_settings(),
        };
        host.delegate(&mut chat.borrow_mut(), AgentId::Sub(0), start);
        // A bash tool cell backed by a background task, so a later `TaskEnd`
        // is a pure child-transcript change (a badge flip).
        apply(&chat, &mut host, calling(AgentId::Sub(0), "c1", "bash"));
        apply(&chat, &mut host, tool_start(AgentId::Sub(0), "c1", "bash"));
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Sub(0),
                "c1",
                "bash",
                bash("sleep 1", "", None, Some(1)),
            ),
        );
        apply(
            &chat,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Sub(0),
                task_id: 1,
                call_id: "c1".into(),
                kind: TaskKind::Bash {
                    command: "sleep 1".into(),
                },
                label: "sleep 1".into(),
            },
        );
        let builder = caching_builder(&chat);
        draw_cached(&builder, CALLED, 70);

        // A notice appended to the child transcript touches no box metadata.
        apply(
            &chat,
            &mut host,
            AgentEvent::Notice {
                agent_id: AgentId::Sub(0),
                text: "sub-child-marker".into(),
            },
        );
        let _ = draw_cached(&builder, CALLED, 70);
        // A background task's terminal badge flip is likewise child-only.
        apply(
            &chat,
            &mut host,
            AgentEvent::TaskEnd {
                agent_id: AgentId::Sub(0),
                task_id: 1,
                call_id: "c1".into(),
                status: TaskStatus::Exited(Some(0)),
                label: "sleep 1".into(),
            },
        );
        let after = draw_cached(&builder, CALLED, 70);

        // A running box bypasses the cache, so it never serves a cached
        // surface: three draws record no hits. If it were cached, the
        // child-only changes (which touch no box metadata) would hit.
        assert_eq!(
            hits(&builder),
            0,
            "a running box bypasses the render cache entirely",
        );
        let body = crate::test_support::rows(&after).join("\n");
        assert!(
            !body.contains("sub-child-marker"),
            "the child notice is not shown in the box: {body}",
        );
        assert!(
            !body.contains("[task #1]"),
            "the child tool cell is not shown in the box: {body}",
        );
    }

    // ---- Render cache: global clears -------------------------------------

    /// A chat with an assistant line and a done tool cell, wrapped for a
    /// full `TranscriptView` draw.
    fn chat_with_tool() -> Rc<RefCell<ChatState>> {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, assistant_text_delta("hi"));
        apply(&chat, &mut host, assistant_message_end(text_message("hi")));
        apply(&chat, &mut host, calling(AgentId::Main, "c1", "read_file"));
        apply(
            &chat,
            &mut host,
            tool_start(AgentId::Main, "c1", "read_file"),
        );
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Main,
                "c1",
                "read_file",
                ToolDetails::Text {
                    summary: "/tmp/x".into(),
                    body: (1..=20)
                        .map(|i| format!("line {i}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                },
            ),
        );
        chat
    }

    /// Toggling `tools_expanded` clears the whole cache, forcing a full miss
    /// on the next draw.
    #[test]
    fn toggling_tools_expanded_clears_the_cache() {
        let chat = chat_with_tool();
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(60, 24);
        let _ = view.draw(&ctx);
        let _ = view.draw(&ctx);
        let hits_before = view.cache.borrow().hits;
        let misses_before = view.cache.borrow().misses;
        assert!(hits_before > 0, "second draw hit");

        view.display.borrow_mut().tools_expanded = true;
        let _ = view.draw(&ctx);
        assert!(
            view.cache.borrow().misses > misses_before,
            "toggling tools_expanded forced misses",
        );
    }

    /// Toggling `show_thinking_block` clears the whole cache.
    #[test]
    fn toggling_hide_thinking_clears_the_cache() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(
            &chat,
            &mut host,
            AgentEvent::MessageUpdate {
                agent_id: AgentId::Main,
                message: AgentMessage::wire(Message::Assistant(assistant_message(Vec::new()))),
                event: AssistantMessageEvent::ThinkingDelta {
                    content_index: 0,
                    delta: "pondering".into(),
                    partial: assistant_message(vec![AssistantContent::Thinking(ThinkingContent {
                        thinking: "pondering".into(),
                        thinking_signature: None,
                        redacted: false,
                    })]),
                },
            },
        );
        let mut view = transcript_view(&chat);
        // Full mode draws the thinking block in place, shown to start with
        // so the toggle hides it.
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Full;
        view.display.borrow_mut().show_thinking_block = true;
        let ctx = draw_ctx(60, 24);
        let _ = view.draw(&ctx);
        let _ = view.draw(&ctx);
        let misses_before = view.cache.borrow().misses;
        assert!(view.cache.borrow().hits > 0, "second draw hit");

        view.display.borrow_mut().show_thinking_block = false;
        let _ = view.draw(&ctx);
        assert!(
            view.cache.borrow().misses > misses_before,
            "toggling show_thinking_block forced misses",
        );
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert!(
            rows.join("\n").contains("Thinking…"),
            "placeholder shown: {rows:?}"
        );
    }

    /// Token-usage rows disappear when `show_token_usage` is off, and the
    /// toggle clears the cache so the change repaints.
    #[test]
    fn toggling_show_token_usage_hides_the_rows_and_clears_the_cache() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        let mut answer = text_message("answer");
        answer.usage.input = 100;
        answer.usage.output = 50;
        apply(&chat, &mut host, assistant_message_end(answer));
        let mut view = transcript_view(&chat);
        view.display.borrow_mut().show_token_usage = true;
        let ctx = draw_ctx(60, 24);
        // On: the usage row renders.
        assert!(
            crate::test_support::rows(&view.draw(&ctx))
                .join("\n")
                .contains("Token Usage"),
            "usage row shown while the setting is on",
        );
        let _ = view.draw(&ctx);
        let misses_before = view.cache.borrow().misses;

        view.display.borrow_mut().show_token_usage = false;
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert!(
            view.cache.borrow().misses > misses_before,
            "toggling show_token_usage forced misses",
        );
        assert!(
            !rows.join("\n").contains("Token Usage"),
            "usage row hidden: {rows:?}"
        );
    }

    /// A hidden token-usage row occupies zero rows, so the entry below it must
    /// still map to its own screen row. Regression: the per-entry row-walk once
    /// floored every entry to one row, which drifted selection and mouse
    /// hit-testing by one row for everything below a hidden row.
    #[test]
    fn hidden_usage_row_keeps_the_row_walk_aligned() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(
            &chat,
            &mut host,
            AgentEvent::Notice {
                agent_id: AgentId::Main,
                text: "AAA".into(),
            },
        );
        // A response that said nothing shows its usage row and no other.
        let mut silent = assistant_message(Vec::new());
        silent.usage.input = 1;
        silent.usage.output = 1;
        apply(&chat, &mut host, assistant_message_end(silent));
        apply(
            &chat,
            &mut host,
            AgentEvent::Notice {
                agent_id: AgentId::Main,
                text: "BBB".into(),
            },
        );
        let mut view = transcript_view(&chat);
        view.display.borrow_mut().show_token_usage = false;
        let ctx = draw_ctx(40, 10);
        let rows = crate::test_support::rows(&view.draw(&ctx));
        let bbb_row = rows
            .iter()
            .position(|r| r.contains("BBB"))
            .expect("BBB visible");

        // A click on BBB's screen row resolves to the Notice B entry, not the
        // hidden usage row sitting (invisibly) between A and B.
        let usage = entry_id(&chat, 1);
        let notice_b = entry_id(&chat, 2);
        let pos = view
            .point_to_sel(i16::try_from(bbb_row).unwrap(), 1)
            .expect("resolves to an entry");
        assert_eq!(pos.entry, notice_b, "click on BBB maps to Notice B");
        assert_ne!(pos.entry, usage, "never the hidden usage row");
    }

    /// Toggling `syntax_highlight` clears the whole cache, so a live change
    /// re-renders code blocks with the new coloring.
    #[test]
    fn toggling_syntax_highlight_clears_the_cache() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(
            &chat,
            &mut host,
            assistant_text_delta("```rust\nlet y = 2;\n```"),
        );
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(60, 24);
        let _ = view.draw(&ctx);
        let _ = view.draw(&ctx);
        let misses_before = view.cache.borrow().misses;
        assert!(view.cache.borrow().hits > 0, "second draw hit");

        // Seeded off (the config default), so flip it on.
        view.display.borrow_mut().syntax_highlight = true;
        let _ = view.draw(&ctx);
        assert!(
            view.cache.borrow().misses > misses_before,
            "toggling syntax_highlight forced misses",
        );
    }

    /// A reset is a new incarnation of the model, and its `EntryId(0)` is not
    /// the old one's, so no cache slot survives it.
    ///
    /// The collision this rules out is cheap to hit rather than exotic: entry
    /// ids restart at 0, the surface cache is keyed `(AgentId, EntryId)`, and
    /// the fingerprint that validates a slot is a length proxy, so two notices
    /// of the same length under the same id agree on every part of the key.
    /// Nothing about the *entry* has changed in a way a fingerprint can see,
    /// because it is a different entry.
    #[test]
    fn a_reset_retires_the_slots_of_the_incarnation_it_ended() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, notice("alpha"));
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(60, 24);
        let _ = view.draw(&ctx);
        let first = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(
            first.contains("alpha"),
            "the first incarnation drew: {first}"
        );
        let retired_id = entry_id(&chat, 0);
        assert!(
            view.cache.borrow().hits > 0,
            "nothing was cached, so there is no stale slot for the reset to \
             retire and this test measures nothing",
        );

        // A different notice of the same length at the same id: same kind, same
        // length, same width, same agent, so the whole key and its validation
        // agree with the retired slot's.
        // A new host serves the session, so the client starts afresh.
        host.attach_to_new_host(&mut chat.borrow_mut(), &Default::default());
        apply(&chat, &mut host, notice("omega"));
        assert_eq!(
            entry_id(&chat, 0),
            retired_id,
            "the new entry must reuse the retired one's id, or nothing collides",
        );

        let rows = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(
            rows.contains("omega") && !rows.contains("alpha"),
            "the new incarnation replayed the surface of the one it replaced: {rows}",
        );
    }

    /// The same retirement, on the path that never draws.
    ///
    /// Select-to-copy lays entries out through the text cache on demand, so a
    /// clear hung off the draw would not cover it: this asks for the text of
    /// `EntryId(0)` before and after a reset and must not be told the old
    /// incarnation's.
    #[test]
    fn a_reset_retires_the_text_of_the_incarnation_it_ended() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, notice("alpha"));
        let mut view = transcript_view(&chat);

        let text_of = |view: &mut TranscriptView, chat: &Rc<RefCell<ChatState>>| {
            let id = entry_id(chat, 0);
            view.entry_rows(id, 60)
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| cell.char.grapheme())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("")
        };
        let before = text_of(&mut view, &chat);
        assert!(
            before.contains("alpha"),
            "the fixture never laid the first entry out, so there is nothing \
             cached to go stale: {before:?}",
        );

        // A new host serves the session, so the client starts afresh.
        host.attach_to_new_host(&mut chat.borrow_mut(), &Default::default());
        apply(&chat, &mut host, notice("omega"));
        let after = text_of(&mut view, &chat);
        assert!(
            after.contains("omega") && !after.contains("alpha"),
            "select-to-copy read the previous incarnation's rows: {after:?}",
        );
    }

    /// A display toggle drops the per-entry text cache, not just the render
    /// cache. The text cache backs a live selection's highlight and copy, so a
    /// stale hit after a toggle would read the pre-toggle wrapping.
    #[test]
    fn display_toggle_drops_the_entry_text_cache() {
        let chat = chat_with_tool();
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(60, 24);
        let _ = view.draw(&ctx);
        let w = view.content_width();
        // Warm the text cache the way a selection would.
        let _ = view.entry_rows(entry_id(&chat, 0), w);
        assert!(!view.entry_text.slots.is_empty(), "text cache warmed");

        view.display.borrow_mut().tools_expanded = true;
        let _ = view.draw(&ctx);
        assert!(
            view.entry_text.slots.is_empty(),
            "a display toggle must drop the per-entry text cache",
        );
    }

    #[test]
    fn switching_active_view_shows_each_agents_current_content() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, notice("main-marker"));
        spawn_sub(&chat, &mut host);
        apply(&chat, &mut host, calling(AgentId::Sub(0), "c1", "bash"));
        apply(
            &chat,
            &mut host,
            tool_end(
                AgentId::Sub(0),
                "c1",
                "bash",
                bash("printf 'child-%s' output", "child-output", Some(0), None),
            ),
        );
        let mut view = transcript_view(&chat);
        // Full mode draws the tool cell with its output.
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Full;
        let ctx = draw_ctx(60, 24);
        let main = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(main.contains("main-marker"), "{main}");
        assert!(!main.contains("child-output"), "{main}");

        chat.borrow_mut().set_active_view(AgentId::Sub(0));
        let _ = view.draw(&ctx);
        let hits_before = view.cache.borrow().hits;
        let child = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(
            child.contains("starting") && !child.contains("main-marker"),
            "{child}"
        );
        assert!(child.contains("child-output"), "{child}");
        assert!(
            view.cache.borrow().hits > hits_before,
            "child surface warmed"
        );

        chat.borrow_mut().set_active_view(AgentId::Main);
        let main = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(main.contains("main-marker"), "{main}");
        assert!(!main.contains("child-output"), "{main}");
        apply(
            &chat,
            &mut host,
            AgentEvent::Notice {
                agent_id: AgentId::Sub(0),
                text: "child-marker".into(),
            },
        );
        chat.borrow_mut().set_active_view(AgentId::Sub(0));
        let child = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(
            child.contains("starting") && child.contains("child-marker"),
            "{child}"
        );
        assert!(!child.contains("main-marker"), "{child}");
        assert!(child.contains("child-output"), "{child}");
    }

    #[test]
    fn set_styles_refreshes_the_rendered_style() {
        let chat = empty_chat();
        apply(&chat, &mut Watcher::default(), user_end("theme marker"));
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(60, 24);
        let body_tint = |surface: &Surface| {
            let row = crate::test_support::rows(surface)
                .iter()
                .position(|row| row.contains("theme marker"))
                .expect("user text visible");
            crate::test_support::flatten(surface)[row][1].style.bg
        };
        let _ = view.draw(&ctx);
        let before = body_tint(&view.draw(&ctx));
        assert_eq!(before, styles().user_message_bg);
        assert!(view.cache.borrow().hits > 0, "user surface warmed");

        let mut changed = styles();
        changed.user_message_bg = Color::Rgb([12, 34, 56]);
        assert_ne!(before, changed.user_message_bg, "theme really changes");
        let expected = changed.user_message_bg;
        view.set_styles(Rc::new(changed));
        assert_eq!(body_tint(&view.draw(&ctx)), expected);
    }

    /// Replacing the model must retire the previous session's surfaces without
    /// requiring the caller to reset the view. Entry ids, lengths, and display
    /// settings coincide, so none of those can distinguish these sessions.
    #[test]
    fn a_swapped_in_session_needs_no_clear_from_its_call_site() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(&chat, &mut host, user_end("hello"));
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(60, 24);
        let _ = view.draw(&ctx);
        let first = crate::test_support::rows(&view.draw(&ctx));
        assert!(
            first.join("\n").contains("hello"),
            "the outgoing session was never drawn, so there is no surface here \
             for a swap to replay: {first:?}",
        );
        assert!(
            view.cache.borrow().hits > 0,
            "the first session's slot was never cached, so there is nothing \
             here for a swap to collide with",
        );

        // Reuse EntryId(0), content length, and display settings.
        {
            let mut fresh = ChatState::new(aj_agent::events::AgentSettings {
                context_window: 0,
                ..cache_settings()
            });
            let mut fresh_host = Watcher::default();
            let _ = fresh_host.give(&mut fresh, user_end("world"));
            *chat.borrow_mut() = fresh;
        }
        // And no `reset_to_tail`. Nothing between the swap and the draw tells
        // the view anything happened.

        let rows = crate::test_support::rows(&view.draw(&ctx)).join("\n");
        assert!(
            rows.contains("world") && !rows.contains("hello"),
            "the swapped-in session was served the previous one's cached \
             surface, so the retirement needs a call site to remember after \
             all: {rows:?}",
        );
    }

    // ---- Per-entry text layout -------------------------------------------

    /// The `EntryId` of the active view's entry at `idx`, for building
    /// `SelPos` values in the selection tests.
    fn entry_id(chat: &Rc<RefCell<ChatState>>, idx: usize) -> EntryId {
        let chat = chat.borrow();
        chat.transcript(chat.active_view())
            .expect("transcript")
            .entries()[idx]
            .id
    }

    /// The alignment guarantee: the per-entry provider wraps byte-identically
    /// to the visible `ListView`. Draw the view into a viewport taller than the
    /// content (so the list shows every line from the top) and assert each
    /// entry's `entry_rows` equals the cells that entry occupies in the
    /// composed frame. This is the property select-to-copy depends on.
    #[test]
    fn entry_rows_match_the_visible_render() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        apply(
            &chat,
            &mut host,
            user_end("the quick brown fox jumps over the lazy dog"),
        );
        apply(
            &chat,
            &mut host,
            assistant_message_end(text_message(
                "a reply long enough to wrap across several rows at this width",
            )),
        );
        let mut view = transcript_view(&chat);
        let (vw, vh) = (20u16, 40u16);

        // Drawing lays entries out through the `ListView` and stashes the cell
        // size / width method the per-entry provider reuses. The transcript
        // bottom-anchors, so content shorter than the viewport ends at the
        // bottom edge rather than starting at row 0.
        let surface = view.draw(&draw_ctx(vw, vh));
        let grid = crate::test_support::flatten(&surface);

        // The bars reserve the last column and the list draws entries at col 0,
        // so entries wrap at content width vw - 1.
        let content_w = vw - 1;
        let id0 = entry_id(&chat, 0);
        let id1 = entry_id(&chat, 1);
        let rows0 = view.entry_rows(id0, content_w);
        let rows1 = view.entry_rows(id1, content_w);
        assert!(rows0.len() > 1 && rows1.len() > 1, "both entries wrapped");
        // The response's usage row follows it.
        let usage = view.entry_rows(entry_id(&chat, 2), content_w);
        let total = rows0.len() + rows1.len() + usage.len();
        assert!(
            total < usize::from(vh),
            "content fits, so the list bottom-anchors it below row 0",
        );

        // Bottom-anchored: the content ends at the viewport bottom, so it
        // starts at `vh - total`. Entry 0 occupies the first `rows0.len()`
        // content rows, entry 1 the ones right after it.
        let start = usize::from(vh) - total;
        for (r, line) in rows0.iter().enumerate() {
            assert_eq!(
                &grid[start + r][..usize::from(content_w)],
                line.as_slice(),
                "entry 0 row {r} differs from the visible render",
            );
        }
        let base = start + rows0.len();
        for (r, line) in rows1.iter().enumerate() {
            assert_eq!(
                &grid[base + r][..usize::from(content_w)],
                line.as_slice(),
                "entry 1 row {r} differs from the visible render",
            );
        }
        // The reserved scrollbar column stays blank while the transcript fits.
        for r in start..usize::from(vh) {
            assert_eq!(grid[r][usize::from(content_w)], Cell::default());
        }
    }

    // ---- Free-form selection ---------------------------------------------

    /// Rows any cell of which carries the selection background.
    fn highlighted_rows(grid: &[Vec<Cell>], bg: Color) -> Vec<usize> {
        grid.iter()
            .enumerate()
            .filter(|(_, row)| row.iter().any(|cell| cell.style.bg == bg))
            .map(|(r, _)| r)
            .collect()
    }

    /// A selection over a known entry range extracts exactly the copied string
    /// (the range the release hands to OSC 52).
    #[test]
    fn selection_extracts_the_copied_text() {
        let chat = chat_with_notices(3);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        // A draw stashes the cell size / width method the provider lays out
        // under.
        let _ = view.draw(&ctx);
        let w = view.content_width();

        // " row 0" from col 1 of entry 0, through " row 1" up to col 6 of
        // entry 1: the notice line, its blank spacer, then the next notice.
        let anchor = SelPos {
            entry: entry_id(&chat, 0),
            line: 0,
            col: 1,
        };
        let caret = SelPos {
            entry: entry_id(&chat, 1),
            line: 0,
            col: 6,
        };
        view.selection = Some(Selection { anchor, caret });
        assert_eq!(view.extract_selection(w, anchor, caret), "row 0\n\nrow 1");
    }

    /// One row of single-width cells from `s`, for the row-range reader test.
    fn cells(s: &str) -> Vec<Cell> {
        s.chars()
            .map(|c| Cell {
                char: Character::new(c.to_string(), 1),
                ..Cell::default()
            })
            .collect()
    }

    #[test]
    fn user_bubble_selection_joins_wraps_and_keeps_partial_endpoints() {
        let text = "alpha   beta abcdefghijklmnopqrstuvwxyz\nnext line";
        let chat = empty_chat();
        apply(&chat, &mut Watcher::default(), user_end(text));
        let mut view = transcript_view(&chat);
        let id = entry_id(&chat, 0);
        for width in [12, 24, 80] {
            let _ = view.draw(&draw_ctx(width, 30));
            let content_width = view.content_width();
            let rows = view.entry_rows(id, content_width);
            let nonblank =
                |row: &Vec<Cell>| row.iter().any(|c| !c.char.grapheme().trim().is_empty());
            let first = rows.iter().position(nonblank).expect("first content row");
            let last = rows.iter().rposition(nonblank).expect("last content row");
            let anchor = SelPos {
                entry: id,
                line: first,
                col: 0,
            };
            let caret = SelPos {
                entry: id,
                line: last,
                col: content_end(&rows[last]),
            };
            assert_eq!(
                view.extract_selection(content_width, anchor, caret),
                text,
                "width={width}"
            );
            assert_eq!(
                view.extract_selection(
                    content_width,
                    SelPos { col: 3, ..anchor },
                    SelPos {
                        col: caret.col - 2,
                        ..caret
                    }
                ),
                "pha   beta abcdefghijklmnopqrstuvwxyz\nnext li",
                "partial selection at width={width}"
            );
        }
    }

    #[test]
    fn code_selection_preserves_source_whitespace_without_fences_or_insets() {
        let code = "fn main() {\n    let value = \"abcdefghijklmnopqrstuvwxyz\";  \n\n                \n    println!(\"界界\");\n}";
        for quoted in [false, true] {
            let source = format!("```rust\n{code}\n```");
            let source = if quoted {
                source
                    .lines()
                    .map(|s| format!("> {s}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                source
            };
            let chat = empty_chat();
            apply(
                &chat,
                &mut Watcher::default(),
                assistant_message_end(text_message(&source)),
            );
            let mut view = transcript_view(&chat);
            let id = entry_id(&chat, 0);
            for highlight in [false, true] {
                view.display.borrow_mut().syntax_highlight = highlight;
                for width in [10, 19, 80] {
                    let _ = view.draw(&draw_ctx(width, 60));
                    let content_width = view.content_width();
                    let rows = view.entry_rows(id, content_width);
                    assert!(
                        rows.iter().flatten().any(|c| c.selection_skip_row),
                        "fixture must render fences"
                    );
                    let anchor = SelPos {
                        entry: id,
                        line: 0,
                        col: 0,
                    };
                    let caret = SelPos {
                        entry: id,
                        line: rows.len() - 2,
                        col: usize::from(content_width),
                    };
                    assert_eq!(
                        view.extract_selection(content_width, anchor, caret),
                        code,
                        "width={width}, quoted={quoted}, highlight={highlight}"
                    );
                    view.selection = Some(Selection { anchor, caret });
                    let grid = surface_rows(&view.draw(&draw_ctx(width, 60)));
                    assert!(
                        grid.iter()
                            .flatten()
                            .filter(|c| c.selection_excluded)
                            .all(|c| c.style.bg != view.styles.selection_bg)
                    );
                }
            }
        }
    }

    #[test]
    fn selection_restores_soft_wraps_but_preserves_logical_breaks() {
        for (source, expected) in [
            (
                "alpha   **beta** abcdefghijklmnopqrstuvwxyz 界界 e\u{301}clair\nnext line\n\nparagraph",
                "alpha   beta abcdefghijklmnopqrstuvwxyz 界界 e\u{301}clair\nnext line\n\nparagraph",
            ),
            (
                "> > alpha   beta abcdefghijklmnopqrstuvwxyz\n> >\n> > end",
                "alpha   beta abcdefghijklmnopqrstuvwxyz\n\nend",
            ),
            (
                "3. alpha beta gamma delta\n4. another item",
                "3. alpha beta gamma delta\n4. another item",
            ),
        ] {
            let chat = empty_chat();
            apply(
                &chat,
                &mut Watcher::default(),
                assistant_message_end(text_message(source)),
            );
            let mut view = transcript_view(&chat);
            let id = entry_id(&chat, 0);
            for width in [12, 19, 40, 100] {
                let _ = view.draw(&draw_ctx(width, 30));
                let content_width = view.content_width();
                let rows = view.entry_rows(id, content_width);
                if width == 12 {
                    assert!(
                        rows.iter()
                            .flatten()
                            .any(|c| c.selection_continuation.is_some()),
                        "fixture must soft-wrap"
                    );
                }
                let anchor = SelPos {
                    entry: id,
                    line: 0,
                    col: 0,
                };
                let caret = SelPos {
                    entry: id,
                    line: rows.len() - 2,
                    col: usize::from(content_width),
                };
                assert_eq!(
                    view.extract_selection(content_width, anchor, caret),
                    expected,
                    "width={width}, source={source:?}"
                );
                assert_eq!(
                    view.extract_selection(content_width, caret, anchor),
                    expected
                );
            }
        }
    }

    #[test]
    fn quote_selection_copies_and_highlights_content_not_borders() {
        let chat = empty_chat();
        apply(
            &chat,
            &mut Watcher::default(),
            assistant_message_end(text_message(
                "> outer\n>\n> > \"inner\" │ literal\n>\n> - item",
            )),
        );
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(50, 20);
        let _ = view.draw(&ctx);
        let id = entry_id(&chat, 0);
        let width = view.content_width();
        let rows = view.entry_rows(id, width);
        let rendered: Vec<String> = rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|c| c.char.grapheme())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        assert_eq!(
            &rendered[..5],
            [
                " │ outer",
                " │",
                " │ │ \"inner\" │ literal",
                " │",
                " │ - item"
            ]
        );
        let anchor = SelPos {
            entry: id,
            line: 0,
            col: 0,
        };
        let caret = SelPos {
            entry: id,
            line: 4,
            col: usize::from(width),
        };
        assert_eq!(
            view.extract_selection(width, anchor, caret),
            "outer\n\n\"inner\" │ literal\n\n- item"
        );
        assert_eq!(
            view.extract_selection(width, caret, anchor),
            "outer\n\n\"inner\" │ literal\n\n- item"
        );
        assert_eq!(
            view.extract_selection(
                width,
                SelPos {
                    line: 2,
                    col: 5,
                    ..anchor
                },
                SelPos {
                    line: 2,
                    col: 12,
                    ..anchor
                }
            ),
            "\"inner\""
        );

        view.selection = Some(Selection { anchor, caret });
        let grid = surface_rows(&view.draw(&ctx));
        let borders: Vec<_> = grid
            .iter()
            .flatten()
            .filter(|c| c.selection_excluded)
            .collect();
        assert!(!borders.is_empty(), "fixture must paint quote borders");
        assert!(
            borders
                .iter()
                .all(|c| c.style.bg != view.styles.selection_bg)
        );
        let literal_bar = grid
            .iter()
            .flatten()
            .find(|c| c.char.grapheme() == "│" && !c.selection_excluded)
            .expect("literal bar remains content");
        assert_eq!(literal_bar.style.bg, view.styles.selection_bg);
    }

    /// The per-row range reader that both extraction and (indirectly) the
    /// highlight rest on: it normalizes reversed endpoints, clamps out-of-range
    /// rows and columns, skips the leading chrome margin, trims trailing pad
    /// per line, and joins rows with `\n`. This is the panic-safety net when a
    /// stale selection outlives a width or content change, so it is exercised
    /// directly.
    #[test]
    fn extract_from_lines_reads_normalized_ranges() {
        let lines = vec![cells(" row 0"), cells(""), cells(" row 1")];
        // Forward substring within a line, and the same range reversed.
        assert_eq!(extract_from_lines(&lines, (0, 1), (0, 4)), "row");
        assert_eq!(extract_from_lines(&lines, (0, 4), (0, 1)), "row");
        // A range that starts in the margin skips it and trims the trailing pad.
        assert_eq!(extract_from_lines(&lines, (0, 0), (0, 40)), "row 0");
        // Multi-line join keeps the blank middle row.
        assert_eq!(extract_from_lines(&lines, (0, 1), (2, 6)), "row 0\n\nrow 1");
        // An out-of-range end row clamps to the last line.
        assert_eq!(
            extract_from_lines(&lines, (0, 1), (99, 3)),
            "row 0\n\nrow 1"
        );
        // A degenerate range is empty.
        assert_eq!(extract_from_lines(&lines, (1, 0), (1, 0)), "");

        let spaced = cells("a   b");
        assert_eq!(
            cell_range_text(&spaced, 1, 4),
            "   ",
            "selected whitespace is not mistaken for layout padding",
        );

        let wide = vec![
            Cell {
                char: Character::new("中", 2),
                ..Cell::default()
            },
            Cell::default(),
            Cell {
                char: Character::new("x", 1),
                ..Cell::default()
            },
        ];
        assert_eq!(cell_range_text(&wide, 0, 3), "中x");
        assert_eq!(
            cell_range_text(&wide, 1, 2),
            "中",
            "a continuation-column range expands to the complete grapheme",
        );
    }

    #[test]
    fn word_classes_match_terminal_selection_conventions() {
        assert_eq!(word_class(" "), WordClass::Whitespace);
        assert_eq!(word_class("\t"), WordClass::Whitespace);
        assert_eq!(word_class("/"), WordClass::Delimiter);
        assert_eq!(word_class("-"), WordClass::Delimiter);
        assert_eq!(word_class("_"), WordClass::Regular);
        assert_eq!(word_class("é"), WordClass::Regular);
        assert_eq!(word_class("🦀"), WordClass::Regular);
    }

    #[test]
    fn click_count_requires_nearby_presses_inside_the_interval() {
        let chat = chat_with_notices(1);
        let mut view = transcript_view(&chat);
        let pos = SelPos {
            entry: entry_id(&chat, 0),
            line: 0,
            col: 2,
        };
        let now = Instant::now();
        assert_eq!(view.click_count(pos, now), 1);
        assert_eq!(view.click_count(pos, now + Duration::from_millis(499)), 2);
        assert_eq!(
            view.click_count(pos, now + Duration::from_millis(1_000)),
            1,
            "the interval is measured from the immediately preceding press",
        );
        assert_eq!(
            view.click_count(SelPos { col: 4, ..pos }, now + Duration::from_millis(1_001),),
            1,
            "movement beyond one cell starts a new sequence",
        );
    }

    /// `content_start` skips at most the one-column chrome margin: a plain
    /// row's text column is found, while content-level leading whitespace past
    /// the margin (a code block's indentation) is preserved, and a row with no
    /// margin keeps its first column.
    #[test]
    fn content_start_skips_only_the_chrome_margin() {
        assert_eq!(content_start(&cells("code")), 0, "no margin");
        assert_eq!(content_start(&cells(" text")), 1, "one blank margin column");
        assert_eq!(
            content_start(&cells("   deep")),
            1,
            "margin skipped, content indentation kept",
        );
        assert_eq!(
            content_start(&cells("    ")),
            1,
            "fully blank row caps at margin"
        );
        assert_eq!(content_start(&cells("")), 0, "empty row has no margin");
    }

    /// A selection spanning two entries highlights the tail of the start row
    /// from `min.col`, the whole interior rows (including an entry's blank
    /// spacer), and the head of the end row up to `max.col`.
    #[test]
    fn selection_highlights_span_multiple_entries() {
        let chat = chat_with_notices(20);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let bg = view.styles.selection_bg;

        // Anchor to the top so entry 0 is at screen rows 0..=1 and entry 1 at
        // rows 2..=3 (each notice is its line plus a blank spacer).
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        let _ = view.draw(&ctx);

        view.selection = Some(Selection {
            anchor: SelPos {
                entry: entry_id(&chat, 0),
                line: 0,
                col: 3,
            },
            caret: SelPos {
                entry: entry_id(&chat, 1),
                line: 0,
                col: 2,
            },
        });
        let surface = view.draw(&ctx);
        let grid = crate::test_support::flatten(&surface);

        assert_eq!(highlighted_rows(&grid, bg), vec![0, 1, 2]);
        // Start row: highlighted from min.col, not before it.
        assert_ne!(grid[0][2].style.bg, bg, "before min.col is untouched");
        assert_eq!(grid[0][3].style.bg, bg, "min.col starts the highlight");
        // Interior row (entry 0's blank spacer): highlighted from the content
        // column to the edge, skipping the chrome margin (semantic selection).
        assert_ne!(grid[1][0].style.bg, bg, "chrome margin is not highlighted");
        assert_eq!(grid[1][1].style.bg, bg, "interior row painted from col 1");
        assert_eq!(grid[1][38].style.bg, bg, "interior row painted to the edge");
        // End row: highlighted up to max.col, not past it.
        assert_eq!(grid[2][1].style.bg, bg, "before max.col is highlighted");
        assert_ne!(grid[2][2].style.bg, bg, "max.col ends the highlight");
    }

    /// A drawn selection highlights only the covered cells (the background is
    /// restyled, the text preserved) and leaves every other cell untouched.
    #[test]
    fn selection_highlights_only_the_covered_cells() {
        let chat = chat_with_notices(20);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let bg = view.styles.selection_bg;

        // Top of the transcript: entry 0 fills screen rows 0..=1, so entry 1
        // (" row 1") starts at screen row 2.
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        let _ = view.draw(&ctx);

        // Highlight " row 1" (entry 1, its first line) content cols [0, 6).
        view.selection = Some(Selection {
            anchor: SelPos {
                entry: entry_id(&chat, 1),
                line: 0,
                col: 0,
            },
            caret: SelPos {
                entry: entry_id(&chat, 1),
                line: 0,
                col: 6,
            },
        });
        let surface = view.draw(&ctx);
        let grid = crate::test_support::flatten(&surface);
        // Read the text of the highlighted cells directly, so the assertion is
        // about the covered text and not the scrollbar thumb in the last column.
        let covered: String = grid[2][0..6].iter().map(|c| c.char.grapheme()).collect();
        assert_eq!(covered, " row 1", "text under the highlight is preserved");

        // The covered cells carry the selection background, except the chrome
        // margin (col 0), which semantic selection never highlights.
        assert_ne!(
            grid[2][0].style.bg, bg,
            "chrome margin (2,0) is not highlighted"
        );
        for c in 1..6 {
            assert_eq!(grid[2][c].style.bg, bg, "cell (2,{c}) is highlighted");
        }
        // Cells past the caret on that row are untouched.
        for c in 6..40 {
            assert_ne!(grid[2][c].style.bg, bg, "cell (2,{c}) is not highlighted");
        }
        // No other row is highlighted.
        assert_eq!(highlighted_rows(&grid, bg), vec![2]);
    }

    /// A selection whose entries lie entirely off-screen paints nothing.
    #[test]
    fn offscreen_selection_paints_nothing() {
        let chat = chat_with_notices(20);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let bg = view.styles.selection_bg;

        // Top of the transcript shows entries 0..=4; select entries well below.
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        let _ = view.draw(&ctx);
        view.selection = Some(Selection {
            anchor: SelPos {
                entry: entry_id(&chat, 15),
                line: 0,
                col: 0,
            },
            caret: SelPos {
                entry: entry_id(&chat, 16),
                line: 0,
                col: 4,
            },
        });
        let grid = crate::test_support::flatten(&view.draw(&ctx));
        assert!(
            highlighted_rows(&grid, bg).is_empty(),
            "off-screen selection painted on screen",
        );
    }

    /// The same entry-relative selection highlights different screen rows as
    /// the viewport scrolls: the selection tracks content, not the viewport.
    #[test]
    fn highlight_tracks_content_across_scroll() {
        let chat = chat_with_notices(20);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let bg = view.styles.selection_bg;

        // Bottom: the last five entries are visible. Highlight " row 16"
        // (entry 16, its first line), which sits at screen row 2.
        let _ = view.draw(&ctx);
        view.selection = Some(Selection {
            anchor: SelPos {
                entry: entry_id(&chat, 16),
                line: 0,
                col: 0,
            },
            caret: SelPos {
                entry: entry_id(&chat, 16),
                line: 0,
                col: 6,
            },
        });
        let surface = view.draw(&ctx);
        let rows = crate::test_support::rows(&surface);
        let grid = crate::test_support::flatten(&surface);
        assert_eq!(rows[2], " row 16", "entry 16 is screen row 2 at the bottom");
        assert_eq!(highlighted_rows(&grid, bg), vec![2]);

        // Scroll up two lines: the same entry moves down two screen rows.
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-2);
        let surface = view.draw(&ctx);
        let rows = crate::test_support::rows(&surface);
        let grid = crate::test_support::flatten(&surface);
        assert_eq!(rows[4], " row 16", "the same content moved down two rows");
        assert_eq!(highlighted_rows(&grid, bg), vec![4]);
    }

    #[test]
    fn plain_click_on_subagent_box_observes_agent_but_edges_and_drags_do_not() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        spawn_sub(&chat, &mut host);
        let mut view = transcript_view(&chat);
        // Full mode draws the sub-agent box that the clicks land on.
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Full;
        let observed = Rc::new(std::cell::Cell::new(None));
        let observed_c = Rc::clone(&observed);
        view.set_on_observe_agent(Box::new(move |id| observed_c.set(Some(id))));
        let ctx = draw_ctx(40, 20);
        let _ = view.draw(&ctx);

        let id = entry_id(&chat, CALLED);
        let positions = view.visible_row_positions(20);
        let box_height = view.entry_height(id, view.content_width());
        let box_row = positions
            .iter()
            .position(|pos| matches!(pos, Some(pos) if pos.entry == id && pos.line == 0))
            .expect("first box row is visible");
        let spacer_row = positions
            .iter()
            .position(
                |pos| matches!(pos, Some(pos) if pos.entry == id && pos.line + 1 == box_height),
            )
            .expect("box spacer is visible");
        let blank_row = positions
            .iter()
            .position(Option::is_none)
            .expect("short transcript leaves a blank top band");
        let box_row = i16::try_from(box_row).expect("row fits");
        let spacer_row = i16::try_from(spacer_row).expect("row fits");
        let blank_row = i16::try_from(blank_row).expect("row fits");

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(5, box_row, mouse::Type::Press));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(5, box_row, mouse::Type::Release));
        assert_eq!(observed.take(), Some(AgentId::Sub(0)));

        for row in [spacer_row, blank_row] {
            let mut ec = EventContext::new();
            view.handle_event(&mut ec, &mouse(5, row, mouse::Type::Press));
            let mut ec = EventContext::new();
            view.handle_event(&mut ec, &mouse(5, row, mouse::Type::Release));
            assert_eq!(observed.get(), None, "row {row} is not clickable");
        }

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(5, box_row, mouse::Type::Press));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(6, box_row, mouse::Type::Drag));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(6, box_row, mouse::Type::Release));
        assert_eq!(observed.get(), None, "a selection drag does not navigate");

        let mut ec = EventContext::new();
        view.handle_event(
            &mut ec,
            &mouse_with_mods(5, box_row, mouse::Type::Press, mouse::Modifiers::SHIFT),
        );
        let mut ec = EventContext::new();
        view.handle_event(
            &mut ec,
            &mouse_with_mods(5, box_row, mouse::Type::Release, mouse::Modifiers::SHIFT),
        );
        assert_eq!(observed.get(), None, "a modified click does not navigate");
    }

    #[test]
    fn agent_hit_testing_uses_the_last_drawn_geometry() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        spawn_sub_id(&chat, &mut host, 0);
        spawn_sub_id(&chat, &mut host, 1);
        let mut view = transcript_view(&chat);
        // Full mode draws the sub-agent boxes that the clicks land on.
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Full;
        let observed = Rc::new(std::cell::Cell::new(None));
        let observed_c = Rc::clone(&observed);
        view.set_on_observe_agent(Box::new(move |id| observed_c.set(Some(id))));
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        // Tall enough for both boxes, each under its response's usage row.
        let ctx = draw_ctx(40, 16);
        let _ = view.draw(&ctx);
        let old_agent_1_row = view
            .agent_hit_rows
            .iter()
            .position(|agent| *agent == Some(AgentId::Sub(1)))
            .expect("agent 1 is visible in the rendered frame");

        let report = (0..20)
            .map(|line| format!("report line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        apply(
            &chat,
            &mut host,
            Sent::run_end(
                AgentId::Sub(0),
                &report,
                aj_agent::events::SubAgentConclusion::Completed,
            ),
        );
        apply(
            &chat,
            &mut host,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Sub(0),
                assignment_pending: false,
                waiting: false,
            },
        );

        let row = i16::try_from(old_agent_1_row).expect("row fits");
        assert_eq!(
            view.subagent_at_point(row, 5),
            Some(AgentId::Sub(1)),
            "live geometry changes do not alter the displayed frame's hit map",
        );
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(5, row, mouse::Type::Press));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(5, row, mouse::Type::Release));
        assert_eq!(observed.get(), Some(AgentId::Sub(1)));

        let _ = view.draw(&ctx);
        assert_eq!(
            view.subagent_at_point(row, 5),
            Some(AgentId::Sub(0)),
            "a redraw installs the expanded box's geometry",
        );
    }

    #[test]
    fn mouse_leave_reset_and_capture_drag_cancel_agent_clicks() {
        let chat = empty_chat();
        let mut host = Watcher::default();
        spawn_sub(&chat, &mut host);
        let mut view = transcript_view(&chat);
        // Full mode draws the sub-agent box that the clicks land on.
        view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Full;
        let observed = Rc::new(std::cell::Cell::new(None));
        let observed_c = Rc::clone(&observed);
        view.set_on_observe_agent(Box::new(move |id| observed_c.set(Some(id))));
        let ctx = draw_ctx(40, 20);
        let _ = view.draw(&ctx);
        let row = i16::try_from(
            view.agent_hit_rows
                .iter()
                .position(Option::is_some)
                .expect("box row is visible"),
        )
        .expect("row fits");

        view.handle_event(&mut EventContext::new(), &mouse(5, row, mouse::Type::Press));
        view.handle_event(&mut EventContext::new(), &Event::MouseLeave);
        view.handle_event(
            &mut EventContext::new(),
            &mouse(5, row, mouse::Type::Release),
        );
        assert_eq!(observed.get(), None, "MouseLeave cancels the click");

        view.handle_event(&mut EventContext::new(), &mouse(5, row, mouse::Type::Press));
        view.reset_to_tail();
        assert_eq!(
            view.subagent_at_point(row, 5),
            None,
            "reset drops stale rendered geometry",
        );
        view.handle_event(
            &mut EventContext::new(),
            &mouse(5, row, mouse::Type::Release),
        );
        assert_eq!(observed.get(), None, "reset cancels the click");

        let _ = view.draw(&ctx);
        view.handle_event(&mut EventContext::new(), &mouse(5, row, mouse::Type::Press));
        view.capture_event(&mut EventContext::new(), &mouse(6, row, mouse::Type::Drag));
        assert_eq!(
            view.agent_click, None,
            "capture-phase drag cancels the click"
        );
        view.handle_event(
            &mut EventContext::new(),
            &mouse(6, row, mouse::Type::Release),
        );
        assert_eq!(observed.get(), None, "drag does not navigate");

        view.reset_to_tail();
        let _ = view.draw(&ctx);
        view.handle_event(&mut EventContext::new(), &mouse(5, row, mouse::Type::Press));
        assert!(
            view.agent_click.is_some(),
            "a plain click is armed before scrolling"
        );
        let mut wheel = match mouse(5, row, mouse::Type::Press) {
            Event::Mouse(mouse) => mouse,
            _ => unreachable!(),
        };
        wheel.button = mouse::Button::WheelUp;
        view.handle_event(&mut EventContext::new(), &Event::Mouse(wheel));
        assert!(
            view.selection_origin.is_some(),
            "scrolling preserves the held gesture"
        );
        view.handle_event(
            &mut EventContext::new(),
            &mouse(5, row, mouse::Type::Release),
        );
        assert_eq!(observed.get(), None, "wheel input cancels the click");
    }

    /// A left press-drag-release over a real range copies the extracted text to
    /// the clipboard via OSC 52 and keeps the range highlighted.
    #[test]
    fn press_drag_release_copies_and_keeps_the_highlight() {
        let chat = chat_with_notices(20);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        let _ = view.draw(&ctx);

        // Press on " row 1" (entry 1, screen row 2 at the top): a fresh anchor,
        // follow-tail off.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(0, 2, mouse::Type::Press));
        assert!(view.selection.is_some(), "press anchors a selection");
        assert!(!view.follow_tail, "press disengages follow-tail");

        // Drag to col 6: the caret follows.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(6, 2, mouse::Type::Drag));
        let sel = view.selection.expect("selection present");
        let id1 = entry_id(&chat, 1);
        assert_eq!(sel.anchor.entry, id1);
        assert_eq!((sel.anchor.line, sel.anchor.col), (0, 0));
        assert_eq!(sel.caret.entry, id1);
        assert_eq!((sel.caret.line, sel.caret.col), (0, 6));

        // Release copies the extracted range via OSC 52 and keeps the
        // highlight.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(6, 2, mouse::Type::Release));
        let copied = ec.cmds.iter().find_map(|cmd| match cmd {
            vaxis::vxfw::Command::CopyToClipboard(text) => Some(text.clone()),
            _ => None,
        });
        assert_eq!(copied.as_deref(), Some("row 1"), "copied the selection");
        assert!(
            view.selection.is_some(),
            "a real range stays highlighted after copy",
        );
    }

    #[test]
    fn double_click_selects_and_drags_by_terminal_word_classes() {
        let chat = chat_with_notices(20);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        let _ = view.draw(&ctx);

        // The first click starts the multi-click sequence. The second press on
        // the `o` in "row 1" selects the complete regular-character run.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(2, 2, mouse::Type::Press));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(2, 2, mouse::Type::Release));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(2, 2, mouse::Type::Press));
        let word = view.selection.expect("double-click selected a word");
        assert_eq!(
            view.extract_selection(view.content_width(), word.anchor, word.caret),
            "row",
        );

        // Dragging onto the digit snaps the moving edge to that whole run and
        // retains the whitespace between the two words.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(5, 2, mouse::Type::Drag));
        let selection = view.selection.expect("word drag kept a selection");
        assert_eq!(
            view.extract_selection(view.content_width(), selection.anchor, selection.caret,),
            "row 1",
        );
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(5, 2, mouse::Type::Release));
        let copied = ec.cmds.iter().find_map(|cmd| match cmd {
            vaxis::vxfw::Command::CopyToClipboard(text) => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(copied, Some("row 1"));
    }

    #[test]
    fn triple_click_selects_the_complete_rendered_line() {
        let chat = chat_with_notices(20);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        let _ = view.draw(&ctx);

        for _ in 0..2 {
            let mut ec = EventContext::new();
            view.handle_event(&mut ec, &mouse(2, 2, mouse::Type::Press));
            let mut ec = EventContext::new();
            view.handle_event(&mut ec, &mouse(2, 2, mouse::Type::Release));
        }
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(2, 2, mouse::Type::Press));
        let line = view.selection.expect("triple-click selected a line");
        assert_eq!(
            view.extract_selection(view.content_width(), line.anchor, line.caret),
            "row 1",
        );
        assert_eq!(line.anchor.col, 0, "line selection starts at the edge");
        assert_eq!(
            line.caret.col,
            usize::from(view.content_width()),
            "line selection reaches the right edge",
        );

        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(2, 2, mouse::Type::Release));
        let copied = ec.cmds.iter().find_map(|cmd| match cmd {
            vaxis::vxfw::Command::CopyToClipboard(text) => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(copied, Some("row 1"));
    }

    /// A select-to-copy release raises the copy toast with the copied
    /// character count, while a plain click raises nothing.
    #[test]
    fn release_toasts_the_copied_character_count() {
        let chat = chat_with_notices(20);
        let theme = Theme::bundled_dark_with_mode(aj_app::theme::ColorMode::Truecolor);
        let toasts: crate::toasts::ToastStack = Rc::default();
        let mut view = TranscriptView::new(
            Rc::clone(&chat),
            &theme,
            Rc::new(std::cell::Cell::new(false)),
            Rc::new(RefCell::new(None)),
            Rc::clone(&toasts),
            Rc::new(RefCell::new(ImageStore::default())),
            Rc::default(),
        );
        let ctx = draw_ctx(40, 10);
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        let _ = view.draw(&ctx);

        // A plain click (no drag) records nothing.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(2, 2, mouse::Type::Press));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(2, 2, mouse::Type::Release));
        assert!(
            crate::toasts::toast_texts(&toasts).is_empty(),
            "a plain click copies nothing"
        );

        // Select " row 1" (entry 1, screen row 2): press at col 0, drag to
        // col 6, release. The chrome margin is skipped, so "row 1" is copied.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(0, 2, mouse::Type::Press));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(6, 2, mouse::Type::Drag));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(6, 2, mouse::Type::Release));

        assert_eq!(
            crate::toasts::toast_texts(&toasts),
            vec!["5 characters copied to clipboard".to_string()],
            "five characters copied (\"row 1\")",
        );
    }

    /// Select-to-copy on a transcript shorter than the viewport. Bottom-anchoring
    /// leaves a blank band above the first entry, yet a drag over the visible
    /// text must select that text and paint the highlight on the content rows,
    /// not the blank band. Without the top-pad offset the screen-row math treats
    /// row 0 as the first content line, so the drag resolves to the empty rows
    /// past the end, copies nothing, and highlights the wrong row.
    #[test]
    fn select_to_copy_on_short_bottom_anchored_transcript() {
        let chat = chat_with_notices(2);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        let bg = view.styles.selection_bg;

        // A fresh short transcript bottom-anchors: two 2-row notices sit at
        // screen rows 6..=9, leaving rows 0..=5 blank. " row 0" lands at row 6.
        let _ = view.draw(&ctx);
        let content_row: i16 = 6;

        // Press past the leading space, then drag across " row 0".
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(1, content_row, mouse::Type::Press));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(6, content_row, mouse::Type::Drag));

        let sel = view.selection.expect("drag anchors a selection");
        assert_eq!(
            sel.anchor.entry,
            entry_id(&chat, 0),
            "anchored on the first entry, not a spurious one past the end",
        );
        assert_eq!((sel.anchor.line, sel.anchor.col), (0, 1));
        assert_eq!((sel.caret.line, sel.caret.col), (0, 6));

        // Release copies the visible text, not the blank band.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(6, content_row, mouse::Type::Release));
        let copied = ec.cmds.iter().find_map(|cmd| match cmd {
            vaxis::vxfw::Command::CopyToClipboard(text) => Some(text.clone()),
            _ => None,
        });
        assert_eq!(copied.as_deref(), Some("row 0"), "copied the visible text");

        // The highlight lands on the content row; the blank top band is untouched.
        let surface = view.draw(&ctx);
        let grid = crate::test_support::flatten(&surface);
        assert_eq!(
            highlighted_rows(&grid, bg),
            vec![6],
            "highlight on the content row, not the blank band",
        );
    }

    /// A drag past the bottom edge auto-scrolls the list so the selection can
    /// span more than one screen.
    #[test]
    fn drag_past_the_bottom_edge_autoscrolls() {
        let chat = chat_with_notices(20);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        // Start scrolled up so there is room to scroll down.
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        let _ = view.draw(&ctx);
        let before = view.list.borrow().scroll_top();

        // Press inside the viewport, then drag below its bottom row.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(2, 5, mouse::Type::Press));
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(2, 20, mouse::Type::Drag));
        let _ = view.draw(&ctx);
        assert!(
            view.list.borrow().scroll_top() > before,
            "dragging past the bottom scrolled the viewport down",
        );
    }

    /// Esc clears a live selection (and is consumed), and a plain click (press
    /// then release at the same point, no drag) clears it too.
    #[test]
    fn esc_and_plain_click_clear_the_selection() {
        let chat = chat_with_notices(20);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 10);
        view.follow_tail = false;
        view.list.borrow_mut().scroll_lines(-1000);
        let _ = view.draw(&ctx);

        let a_selection = || Selection {
            anchor: SelPos {
                entry: entry_id(&chat, 1),
                line: 0,
                col: 0,
            },
            caret: SelPos {
                entry: entry_id(&chat, 1),
                line: 0,
                col: 6,
            },
        };

        // Esc clears.
        view.selection = Some(a_selection());
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &key_press(Key::ESCAPE, Modifiers::empty()));
        assert!(view.selection.is_none(), "Esc cleared the selection");
        assert!(ec.consume_event, "Esc was consumed");

        // A plain click clears: a press re-anchors a zero-width selection, and
        // the release with no drag drops it.
        view.selection = Some(a_selection());
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(4, 5, mouse::Type::Press));
        let sel = view.selection.expect("press re-anchored");
        assert!(sel.anchor == sel.caret, "a press is a zero-width selection");
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(4, 5, mouse::Type::Release));
        assert!(
            view.selection.is_none(),
            "a plain click cleared the selection"
        );
    }

    #[test]
    fn suspend_frees_caches_and_preserves_reading_position_and_selection() {
        use vaxis::vxfw::ScrollableView;

        let chat = chat_with_notices(50);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 9);
        view.draw(&ctx);
        view.page_up(&mut EventContext::new());
        view.draw(&ctx);
        view.handle_event(&mut EventContext::new(), &mouse(1, 1, mouse::Type::Press));
        view.handle_event(&mut EventContext::new(), &mouse(5, 1, mouse::Type::Drag));
        let before = crate::test_support::rows(&view.draw(&ctx));
        let selection = view.selection.expect("a range is selected");
        assert!(selection.anchor != selection.caret);
        let text = view.extract_selection(view.content_width(), selection.anchor, selection.caret);
        assert!(!text.is_empty());
        assert!(!view.cache.borrow().slots.is_empty());
        assert!(!view.entry_text.slots.is_empty());
        assert!(view.list.borrow().content_extent().is_some());
        let top = view.list.borrow().scroll_top();
        let offset = view.list.borrow().scroll_offset();
        assert!(top > 0);
        assert!(offset > 0, "fixture exercises an intra-entry line offset");
        assert!(!view.follow_tail);

        view.suspend();
        assert_eq!(view.cache.borrow().slots.capacity(), 0);
        assert_eq!(view.entry_text.slots.capacity(), 0);
        assert_eq!(view.agent_hit_rows.capacity(), 0);
        assert!(view.list.borrow().content_extent().is_none());
        assert_eq!(view.list.borrow().scroll_top(), top);
        assert_eq!(view.list.borrow().scroll_offset(), offset);
        assert!(view.selection == Some(selection));
        assert!(!view.follow_tail);
        assert!(view.selection_origin.is_none());
        assert_eq!(crate::test_support::rows(&view.draw(&ctx)), before);
        assert_eq!(
            view.extract_selection(view.content_width(), selection.anchor, selection.caret),
            text
        );

        // The abandoned press must neither extend the retained highlight nor
        // copy it when its orphan drag and release reach the resumed tree.
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(9, 3, mouse::Type::Drag));
        view.handle_event(&mut ec, &mouse(9, 3, mouse::Type::Release));
        assert!(view.selection == Some(selection));
        assert!(ec.cmds.is_empty());
    }

    #[test]
    fn suspend_preserves_follow_tail() {
        let chat = chat_with_notices(50);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 11);
        view.draw(&ctx);
        assert!(view.follow_tail);
        view.suspend();
        assert!(view.follow_tail);
        apply(
            &chat,
            &mut Watcher::default(),
            user_end("arrived while hidden"),
        );
        let rows = crate::test_support::rows(&view.draw(&ctx));
        assert!(view.follow_tail);
        assert!(view.list.borrow().is_at_bottom());
        assert!(rows.iter().any(|row| row.contains("arrived while hidden")));
    }

    #[test]
    fn suspend_stops_scroll_tick_without_moving_the_viewport() {
        let chat = chat_with_notices(50);
        let view = Rc::new(RefCell::new(transcript_view(&chat)));
        view.borrow_mut().set_widget_ref(Rc::downgrade(&view));
        let ctx = draw_ctx(40, 11);
        view.borrow_mut().draw(&ctx);
        let mut ec = EventContext::new();
        view.borrow_mut().page_up(&mut ec);
        assert!(view.borrow().scroll_anim.is_some());
        assert!(view.borrow().scroll_tick_scheduled);
        let before = crate::test_support::rows(&view.borrow_mut().draw(&ctx));
        view.borrow_mut().suspend();
        assert!(view.borrow().scroll_tick_scheduled);
        let mut ec = EventContext::new();
        view.borrow_mut().handle_event(&mut ec, &Event::Tick);
        assert!(ec.cmds.is_empty());
        assert!(!ec.redraw);
        assert!(!view.borrow().scroll_tick_scheduled);
        assert!(view.borrow().scroll_anim.is_none());
        assert_eq!(
            crate::test_support::rows(&view.borrow_mut().draw(&ctx)),
            before
        );
    }

    #[test]
    fn suspend_cancels_the_scrollbar_thumb_drag() {
        let chat = chat_with_notices(50);
        let mut view = transcript_view(&chat);
        let ctx = draw_ctx(40, 11);
        view.draw(&ctx);
        let mut ec = EventContext::new();
        view.handle_event(&mut ec, &mouse(39, 10, mouse::Type::Press));
        assert!(ec.consume_event, "the thumb grabbed the press");
        view.suspend();
        view.draw(&ctx);
        let mut ec = EventContext::new();
        view.capture_event(&mut ec, &mouse(20, 0, mouse::Type::Drag));
        assert!(!ec.consume_event, "the thumb no longer owns this drag");
        view.draw(&ctx);
        assert!(view.list.borrow().is_at_bottom());
    }

    // ---- Tool cells, as a client folds them from entries and events ------

    /// One client of a session and the chat it folds into, for rendering
    /// what the real fold shows.
    struct Seat {
        client: aj_app::client::ThreadClient,
        chat: Rc<RefCell<ChatState>>,
    }

    const SEAT_SESSION: &str = "session";
    const SEAT_EPOCH: &str = "epoch";

    impl Seat {
        fn apply(&mut self, frame: aj_wire::Frame) {
            let _ = self.client.apply(&mut self.chat.borrow_mut(), frame);
        }

        /// Attach to a session that holds `entries`, on a host whose main
        /// agent has a turn open or not.
        fn attached(working: bool, entries: Vec<aj_wire::Frame>) -> Self {
            let mut seat = Self {
                client: aj_app::client::ThreadClient::new(SEAT_SESSION.into()),
                chat: empty_chat(),
            };
            seat.apply(aj_wire::Frame::State {
                thread: None,
                turn_interrupted: false,
                session: SEAT_SESSION.into(),
                epoch: SEAT_EPOCH.into(),
                opens_block: true,
                working,
                settings: cache_settings(),
                oracle_settings: None,
                goal: None,
                turn_outcome: None,
                credential_warning: None,
                sub_agents: Default::default(),
                draft_context: None,
                task_notifications: Vec::new(),
            });
            seat.apply(aj_app::test_support::fresh_block(SEAT_SESSION, SEAT_EPOCH));
            let last = u64::try_from(entries.len()).expect("fits") + 1;
            for frame in entries {
                seat.apply(frame);
            }
            seat.apply(aj_wire::Frame::CaughtUp {
                thread: None,
                session: SEAT_SESSION.into(),
                epoch: SEAT_EPOCH.into(),
                last_seq: last,
                tasks: Default::default(),
                queues: Default::default(),
            });
            seat
        }

        fn live(&mut self, event: AgentEvent) {
            self.apply(aj_wire::Frame::Event {
                thread: None,
                session: SEAT_SESSION.into(),
                epoch: SEAT_EPOCH.into(),
                event: event.into(),
            });
        }

        /// The transcript as drawn, without the rows that are blank.
        fn text(&self) -> String {
            let mut view = transcript_view(&self.chat);
            view.display.borrow_mut().show_token_usage = false;
            // Full mode draws each tool cell, which is what a seat compares.
            view.display.borrow_mut().transcript_mode = aj_conf::TranscriptMode::Full;
            let text = transcript_text(&mut view, 44);
            let rows = text.lines().map(str::trim_end);
            rows.filter(|row| !row.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    fn seat_entry(seq: u64, message: Message) -> aj_wire::Frame {
        let message = AgentMessage::wire(message);
        aj_app::test_support::message_entry(SEAT_SESSION, SEAT_EPOCH, seq, message)
    }

    /// The commit of a response that calls bash once per command, under
    /// the command as the call's id.
    fn seat_calling(seq: u64, commands: &[&str]) -> aj_wire::Frame {
        let mut message = text_message("Running it.");
        message.stop_reason = StopReason::ToolUse;
        for command in commands {
            let call = aj_models::types::ToolCall {
                is_raw: false,
                id: command.to_string(),
                name: "bash".into(),
                arguments: serde_json::json!({ "command": command }),
            };
            message.content.push(AssistantContent::ToolCall(call));
        }
        seat_entry(seq, Message::Assistant(message))
    }

    /// The commit of the result of the call that ran `command`.
    fn seat_result(seq: u64, command: &str, stdout: &str, is_error: bool) -> aj_wire::Frame {
        let details = bash(command, stdout, (!is_error).then_some(0), None);
        let mut result =
            aj_models::types::ToolResultMessage::text(command, "bash", stdout, is_error);
        result.details = Some(serde_json::to_value(details).expect("details serialize"));
        seat_entry(seq, Message::ToolResult(result))
    }

    fn seat_prompt() -> aj_wire::Frame {
        let prompt = aj_models::types::UserMessage::text("Build it");
        seat_entry(2, Message::User(prompt))
    }

    /// What a tool call's cell shows through its host, for a client that
    /// attached while the call ran and for one that watched.
    #[test]
    fn a_tool_cell_reads_the_same_for_a_late_and_a_watching_client() {
        let start = |command: &str| AgentEvent::ToolExecutionStart {
            agent_id: AgentId::Main,
            call_id: command.into(),
            tool: "bash".into(),
            args: serde_json::json!({ "command": command }),
        };
        let progress = |command: &str, stdout: &str| AgentEvent::ToolExecutionUpdate {
            agent_id: AgentId::Main,
            call_id: command.into(),
            tool: "bash".into(),
            args: serde_json::json!({ "command": command }),
            partial: bash(command, stdout, None, None),
            content: Vec::new().into(),
        };

        // What a host announces after the commit of a call's result.
        let ended = |command: &str| AgentEvent::ToolExecutionEnd {
            agent_id: AgentId::Main,
            call_id: command.into(),
            tool: "bash".into(),
            is_error: false,
        };

        // A call that waits or runs, as a client sees it that attached
        // after the response was committed.
        let mut late = Seat::attached(true, vec![seat_prompt(), seat_calling(3, &["make"])]);
        let waiting = [" Build it", " Running it.", " … bash(command=\"make\")"].join("\n");
        assert_eq!(late.text(), waiting);

        // The same call for a client that watched: it has the output so far.
        let mut watching = Seat::attached(false, Vec::new());
        watching.apply(seat_prompt());
        watching.apply(seat_calling(3, &["make"]));
        assert_eq!(watching.text(), waiting, "before the call starts");
        watching.live(start("make"));
        assert_eq!(watching.text(), waiting, "a start changes no look");
        watching.live(progress("make", "cc -c main.c\n"));
        let running = [
            " Build it",
            " Running it.",
            " … bash(command=\"make\")",
            " $ make",
            " cc -c main.c",
        ]
        .join("\n");
        assert_eq!(watching.text(), running);

        // The result's entry finishes the cell for both. The end that is
        // announced after it changes nothing.
        for seat in [&mut late, &mut watching] {
            seat.apply(seat_result(4, "make", "cc -c main.c\ncc -o app\n", false));
        }
        watching.live(ended("make"));
        let done = [
            " Build it",
            " Running it.",
            " ✓ bash(command=\"make\")",
            " $ make",
            " cc -c main.c",
            " cc -o app",
            " [exit 0]",
        ]
        .join("\n");
        assert_eq!(late.text(), done);
        assert_eq!(watching.text(), done);

        // Two calls of one response. The result of the second is
        // committed first.
        let mut parallel = Seat::attached(false, Vec::new());
        parallel.apply(seat_prompt());
        parallel.apply(seat_calling(3, &["make test", "make lint"]));
        parallel.live(start("make test"));
        parallel.live(start("make lint"));
        parallel.apply(seat_result(4, "make lint", "clean\n", false));
        parallel.live(ended("make lint"));
        let out_of_order = [
            " Build it",
            " Running it.",
            " … bash(command=\"make test\")",
            " ✓ bash(command=\"make lint\")",
            " $ make lint",
            " clean",
            " [exit 0]",
        ]
        .join("\n");
        assert_eq!(parallel.text(), out_of_order);
        parallel.apply(seat_result(5, "make test", "3 passed\n", false));
        parallel.live(ended("make test"));
        let both = [
            " Build it",
            " Running it.",
            " ✓ bash(command=\"make test\")",
            " $ make test",
            " 3 passed",
            " [exit 0]",
            " ✓ bash(command=\"make lint\")",
            " $ make lint",
            " clean",
            " [exit 0]",
        ]
        .join("\n");
        assert_eq!(parallel.text(), both);

        // A call without a result on a session whose turn is not open
        // reads as a call that got no answer: the cell a client that
        // watched keeps when a turn ends under it.
        let unanswered = Seat::attached(false, vec![seat_prompt(), seat_calling(3, &["make"])]);
        assert_eq!(unanswered.text(), waiting);
        // The host answers such a call when it settles the turn.
        let mut settled = unanswered;
        let interrupted = "Previous session was interrupted.";
        let answer = aj_models::types::ToolResultMessage::text("make", "bash", interrupted, true);
        settled.apply(seat_entry(4, Message::ToolResult(answer)));
        let failed = [
            " Build it",
            " Running it.",
            " ✗ bash(command=\"make\")",
            " bash",
            " Previous session was interrupted.",
        ]
        .join("\n");
        assert_eq!(settled.text(), failed);
    }
}
