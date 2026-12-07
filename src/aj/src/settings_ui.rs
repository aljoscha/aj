//! Config-editing overlays: the thinking, speed and model selectors, the settings
//! and project-settings windows, and the skills window.
//!
//! # Two shapes
//!
//! The thinking, speed and model selectors are confirm-and-close pick lists built on
//! [`FilterableSelect`]. Confirming parks a [`SelectorActivity`] the host loop
//! applies through the shared settings core, then the overlay closes.
//!
//! The settings, project-settings, and skills windows stay open across edits.
//! They are built on [`SettingList`], a navigable list of `label  value` rows
//! with a filter box. Cycle rows (bools, enums) cycle in place; submenu rows
//! push a child overlay (a picker, a one-line editor, or a nested toggle
//! list). Every edit parks a [`SelectorActivity`] the host drains and applies.
//! The windows never close themselves on an edit; only Esc closes them.
//!
//! # Focus and the host boundary
//!
//! The top-level overlays are opened from the drive loop, which owns the
//! session world but has no [`EventContext`] to move focus. So the open
//! functions here only push onto the stack; the host posts a refocus app event
//! and the shell moves focus onto the top overlay. Submenus, by contrast, are
//! opened from inside a widget's capture handler (in dispatch), so they move
//! focus directly.
//!
//! NOTE(aljoscha): one consequence of opening from the host is that a
//! palette-launched selector does not keep the palette as its parent. The
//! palette confirm parks a command and closes back to the editor before the
//! host opens the selector, so its Esc returns to the editor, not the palette.
//! The read-only overlays (help, auth, ...) open from within the palette
//! dispatch and do keep it underneath. This is a known chaining gap versus
//! `aj`, which keeps the palette as the parent for palette-opened selectors.
//! Closing it means either reaching the session world from dispatch or teaching
//! the shared open/close paths to distinguish a confirm (tear down to the
//! editor) from a cancel (step back to the palette), neither of which is small.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use aj_agent::events::AgentId;
use aj_app::commands::{THINKING_LEVELS, ThinkingOption, thinking_levels_for};
use aj_app::footer::format_tokens;
use aj_app::keybindings::{ACTION_SETTINGS_CLEAR, action_shortcut};
use aj_app::settings::ConfigTarget;
use aj_conf::{Config, ValueKind};
use aj_models::ThinkingConfig;
use aj_models::registry::ModelInfo;
use vaxis::cell::Style;
use vaxis::key::{Key, Modifiers};
use vaxis::vxfw::{
    Builder, DrawContext, Event, EventContext, FILTER_MARKER, FilterableSelect, ListView, MaxSize,
    OverlayWindow, PromptInput, RelativePoint, RichText, ScrollBars, SelectItem, SelectStyles,
    SelectableRow, Size, Source, SubSurface, Surface, TextField, TextSpan, Widget, WidgetRef,
    WidthBasis, draw_widget, to_widget_ref,
};

use crate::keymap::action_matches;
use crate::overlay::{
    OpenOverlay, OverlayChrome, OverlayPlacement, OverlayStack, close_all, close_top,
    subtitle_confirm_close, subtitle_edit_close,
};

pub(crate) use aj_app::settings::{MODEL_SETTING_ID, UNSET_VALUE};

/// A model picker can configure a live agent or the Oracle consultations in the next main turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectorTarget {
    Agent(AgentId),
    Oracle,
}

impl From<AgentId> for SelectorTarget {
    fn from(agent: AgentId) -> Self {
        Self::Agent(agent)
    }
}

/// A confirmed edit parked by an overlay for the drive loop to apply through
/// the shared settings core. The overlays cannot reach the async cores or the
/// `SessionCore`, so they only record intent; the host reconciles.
pub(crate) enum SelectorActivity {
    /// A session-only Oracle choice, always targeting Main.
    OracleConfirmed {
        owner: crate::interactive::SettingsOwner,
        axis: aj_app::host::SettingsAxis,
    },
    /// A thinking level was confirmed for `target` (session-scoped).
    ThinkingConfirmed {
        owner: crate::interactive::SettingsOwner,
        target: AgentId,
        level: Option<ThinkingConfig>,
    },
    /// A speed preference was confirmed for `target` (session-scoped).
    SpeedConfirmed {
        owner: crate::interactive::SettingsOwner,
        target: AgentId,
        speed: Option<aj_models::types::Speed>,
    },
    /// A model was confirmed for `target` (session-scoped).
    ModelConfirmed {
        owner: crate::interactive::SettingsOwner,
        target: AgentId,
        info: Box<ModelInfo>,
    },
    /// A settings-window value change to persist to `target`'s layer.
    SettingChange {
        owner: crate::interactive::SettingsOwner,
        target: ConfigTarget,
        id: String,
        value: String,
    },
    /// A project override cleared; `inherited` is the value the live effect
    /// reverts to.
    SettingClear {
        owner: crate::interactive::SettingsOwner,
        id: String,
        inherited: String,
    },
    /// A skills-window toggle: enable or disable `name` for new sessions.
    SkillToggle {
        owner: crate::interactive::SettingsOwner,
        name: String,
        disable: bool,
    },
    /// A confirmed field edit in the session environment window.
    EnvironmentEdit(crate::session_env::EnvEdit),
}

/// Handles the drive loop keeps for a live settings window: the row list
/// (so an apply failure can revert a row and a theme swap can re-tint it),
/// the window chrome (so a theme swap re-tints its border), and the host
/// read the window opened with, taken by the drive loop once. Cleared when
/// the window closes.
pub(crate) struct SettingsUi {
    pub(crate) list: Rc<RefCell<SettingList>>,
    window: Rc<RefCell<OverlayWindow>>,
}

impl SettingsUi {
    /// The displayed value of the row with `id`, or `None` for an unknown id.
    #[cfg(test)]
    pub(crate) fn value_of(&self, id: &str) -> Option<String> {
        self.list.borrow().value_of(id)
    }

    /// Re-tint the open window after a runtime theme swap.
    pub(crate) fn restyle(&self, chrome: &OverlayChrome) {
        self.list.borrow().set_styles(chrome.select.clone());
        let mut window = self.window.borrow_mut();
        window.border_style = chrome.border;
        window.title_style = chrome.title;
        window.subtitle_style = chrome.subtitle;
    }
}

// ============================================================================
// Shared helpers
// ============================================================================

/// Push a titled overlay window wrapping `child` onto the stack, styled from
/// `chrome`. Returns the window handle so the caller can keep it for a later
/// re-tint. Does not move focus: the caller (host or dispatch) owns that.
pub(crate) fn push_window(
    stack: &Rc<RefCell<OverlayStack>>,
    chrome: &OverlayChrome,
    title: &str,
    subtitle: String,
    child: WidgetRef,
    focus: WidgetRef,
    placement: OverlayPlacement,
) -> Rc<RefCell<OverlayWindow>> {
    let mut window = OverlayWindow::new(title, child);
    window.subtitle = subtitle;
    window.border_style = chrome.border;
    window.title_style = chrome.title;
    window.subtitle_style = chrome.subtitle;
    let window = Rc::new(RefCell::new(window));
    stack.borrow_mut().push(OpenOverlay {
        widget: to_widget_ref(Rc::clone(&window)),
        focus,
        placement,
    });
    window
}

/// An inert, cancellable list until the opening host supplies its choices.
pub(crate) fn open_selector_loading(
    stack: &Rc<RefCell<OverlayStack>>,
    editor: &WidgetRef,
    chrome: &OverlayChrome,
    title: &str,
) -> Rc<RefCell<FilterableSelect>> {
    let select = Rc::new(RefCell::new(FilterableSelect::new(
        vec![SelectItem::new("Loading host models…", "")],
        chrome.select.clone(),
    )));
    let stack_cancel = Rc::clone(stack);
    let editor_cancel = Rc::clone(editor);
    select.borrow_mut().on_cancel = Some(Box::new(move |ctx| {
        close_top(&stack_cancel, ctx, &editor_cancel)
    }));
    let focus = select.borrow().focus_target();
    push_window(
        stack,
        chrome,
        title,
        subtitle_confirm_close(),
        to_widget_ref(Rc::clone(&select)),
        focus,
        OverlayPlacement::Small,
    );
    select
}

// ============================================================================
// Thinking selector
// ============================================================================

/// Pick-list rows for the thinking levels, current one tagged `(current)`.
fn thinking_items(current_name: &str, levels: &[&ThinkingOption]) -> Vec<SelectItem> {
    levels
        .iter()
        .map(|level| {
            let label = if level.name == current_name {
                format!("{} (current)", level.name)
            } else {
                level.name.to_string()
            };
            let item = SelectItem::new(label, level.name);
            if level.description.is_empty() {
                item
            } else {
                item.with_description(level.description)
            }
        })
        .collect()
}

/// Speed choices advertised by the selected model. Default leaves resolution to
/// the host, including models absent from its catalog.
pub(crate) fn speed_items(current: &str, model: Option<&ModelInfo>) -> Vec<SelectItem> {
    let label = |name: &str, key: &str| {
        if key == current {
            format!("{name} (current)")
        } else {
            name.to_string()
        }
    };
    let mut items = vec![
        SelectItem::new(label("Default", UNSET_VALUE), UNSET_VALUE)
            .with_description("Use the model's default speed."),
        SelectItem::new(label("Standard", "standard"), "standard")
            .with_description("Use standard speed, without an accelerated or flexible mode."),
    ];
    if let Some(model) = model {
        for mode in &model.speed_modes {
            let key = mode.speed.to_string();
            if key == "standard" {
                continue;
            }
            let mut description = mode.description.clone();
            if let Some(cost) = &mode.cost
                && let Some(price) = format_price(cost.input, cost.output)
            {
                if !description.is_empty() {
                    description.push_str(" · ");
                }
                description.push_str(&price);
            }
            items.push(SelectItem::new(label(&mode.name, &key), key).with_description(description));
        }
    }
    if !current.is_empty() && !items.iter().any(|item| item.filter_key == current) {
        items.push(
            SelectItem::new(
                format!("{current} (current, not offered by this model)"),
                current,
            )
            .with_description("This model may ignore it."),
        );
    }
    items
}

/// Fill the speed selector from the opening host's model catalog.
pub(crate) fn fill_speed(
    handles: &crate::interactive::OverlayHandles,
    select: &Rc<RefCell<FilterableSelect>>,
    owner: crate::interactive::SettingsOwner,
    catalog: &[ModelInfo],
    target: AgentId,
    model: Option<&(String, String)>,
    current: Option<&str>,
) {
    let model = model.and_then(|(provider, id)| {
        catalog
            .iter()
            .find(|info| &info.provider == provider && &info.id == id)
    });
    let current = current.unwrap_or(UNSET_VALUE);
    select.borrow().set_items(speed_items(current, model));
    select
        .borrow()
        .select_matching(|item| item.filter_key == current);
    let activity = Rc::clone(&handles.activity);
    let stack = Rc::clone(&handles.stack);
    let editor = Rc::clone(&handles.editor);
    select.borrow_mut().on_confirm = Some(Box::new(move |ctx, item| {
        let speed = if item.filter_key == UNSET_VALUE {
            None
        } else {
            let Ok(speed) = item.filter_key.parse() else {
                return;
            };
            Some(speed)
        };
        activity
            .borrow_mut()
            .push(SelectorActivity::SpeedConfirmed {
                owner: owner.clone(),
                target,
                speed,
            });
        close_all(&stack, ctx, &editor);
    }));
}

/// Fill the opening selector with the host model's supported thinking levels.
/// Models absent from the catalog expose generic choices for the host to validate.
pub(crate) fn fill_thinking(
    handles: &crate::interactive::OverlayHandles,
    select: &Rc<RefCell<FilterableSelect>>,
    owner: crate::interactive::SettingsOwner,
    catalog: &[ModelInfo],
    target: impl Into<SelectorTarget>,
    model: Option<&(String, String)>,
    current: Option<&str>,
) {
    let supported = model
        .and_then(|(provider, id)| {
            catalog
                .iter()
                .find(|info| &info.provider == provider && &info.id == id)
        })
        .map(thinking_levels_for)
        .unwrap_or_else(|| THINKING_LEVELS.iter().collect());
    let target = target.into();
    let current_name = current.unwrap_or("");
    select
        .borrow()
        .set_items(thinking_items(current_name, &supported));
    select
        .borrow()
        .select_matching(|item| item.filter_key == current_name);
    {
        let mut sel = select.borrow_mut();
        let activity = Rc::clone(&handles.activity);
        let stack_c = Rc::clone(&handles.stack);
        let editor_c = Rc::clone(&handles.editor);
        sel.on_confirm = Some(Box::new(move |ctx, item| {
            if let Some(level) = aj_models::thinking_config_from_name(&item.filter_key) {
                activity.borrow_mut().push(match target {
                    SelectorTarget::Agent(target) => SelectorActivity::ThinkingConfirmed {
                        owner: owner.clone(),
                        target,
                        level,
                    },
                    SelectorTarget::Oracle => SelectorActivity::OracleConfirmed {
                        owner: owner.clone(),
                        axis: aj_app::host::SettingsAxis::OracleThinking(level),
                    },
                });
            }
            // A confirmed pick is terminal: tear the whole stack down
            // (palette included) back to the transcript. Cancel uses
            // `close_top`, which returns to the palette underneath.
            close_all(&stack_c, ctx, &editor_c);
        }));
    }
}

// ============================================================================
// Model selector
// ============================================================================

/// The unique filter key for a catalog entry: `"{provider} {id} {name}"`. The
/// confirm path recovers the [`ModelInfo`] by matching this back against the
/// catalog (provider + id are unique), and the label's `(current)` tag never
/// enters it.
fn model_filter_key(info: &ModelInfo) -> String {
    format!("{} {} {}", info.provider, info.id, info.name)
}

/// Pick-list rows for the model catalog, current one tagged `(current)`. The
/// description column carries the wire identity and context window so
/// same-named models across providers are distinguishable.
fn model_items(catalog: &[ModelInfo], current: Option<&(String, String)>) -> Vec<SelectItem> {
    catalog
        .iter()
        .map(|info| {
            let is_current = current.is_some_and(|(p, id)| *p == info.provider && *id == info.id);
            let label = if is_current {
                format!("{} (current)", info.name)
            } else {
                info.name.clone()
            };
            let mut description = format!(
                "{} · {} · {}",
                info.provider,
                info.id,
                format_tokens(info.context_window)
            );
            if let Some(price) = format_price(info.cost.input, info.cost.output) {
                description.push_str(" · ");
                description.push_str(&price);
            }
            SelectItem::new(label, model_filter_key(info)).with_description(description)
        })
        .collect()
}

/// Compact per-million-token input/output price for a selector row, e.g.
/// `$1.75/$14`. Returns `None` when both rates are zero (free or unknown),
/// so the row omits the segment rather than showing `$0/$0`.
fn format_price(input: f64, output: f64) -> Option<String> {
    if input <= 0.0 && output <= 0.0 {
        return None;
    }
    Some(format!("${}/${}", trim_price(input), trim_price(output)))
}

/// Render a dollar-per-million rate without trailing zeros: `14.0 -> "14"`,
/// `2.5 -> "2.5"`, `1.75 -> "1.75"`. Rates carry at most two decimals.
fn trim_price(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Fill the opening selector with the host catalog and preselect its current model.
pub(crate) fn fill_model(
    handles: &crate::interactive::OverlayHandles,
    select: &Rc<RefCell<FilterableSelect>>,
    owner: crate::interactive::SettingsOwner,
    catalog: Arc<Vec<ModelInfo>>,
    target: impl Into<SelectorTarget>,
    current: Option<(String, String)>,
) {
    let target = target.into();
    select
        .borrow()
        .set_items(model_items(&catalog, current.as_ref()));
    if let Some(info) = current
        .as_ref()
        .and_then(|(p, id)| catalog.iter().find(|m| m.provider == *p && m.id == *id))
    {
        let key = model_filter_key(info);
        select
            .borrow()
            .select_matching(|item| item.filter_key == key);
    }
    {
        let mut sel = select.borrow_mut();
        let activity = Rc::clone(&handles.activity);
        let stack_c = Rc::clone(&handles.stack);
        let editor_c = Rc::clone(&handles.editor);
        let catalog_c = Arc::clone(&catalog);
        sel.on_confirm = Some(Box::new(move |ctx, item| {
            if let Some(info) = catalog_c
                .iter()
                .find(|m| model_filter_key(m) == item.filter_key)
            {
                activity.borrow_mut().push(match target {
                    SelectorTarget::Agent(target) => SelectorActivity::ModelConfirmed {
                        owner: owner.clone(),
                        target,
                        info: Box::new(info.clone()),
                    },
                    SelectorTarget::Oracle => SelectorActivity::OracleConfirmed {
                        owner: owner.clone(),
                        axis: aj_app::host::SettingsAxis::OracleModel(info.clone()),
                    },
                });
            }
            // A confirmed pick is terminal: tear the whole stack down
            // (palette included) back to the transcript. Cancel uses
            // `close_top`, which returns to the palette underneath.
            close_all(&stack_c, ctx, &editor_c);
        }));
    }
}

// ============================================================================

// ============================================================================
// SettingList: the stay-open editable list
// ============================================================================

/// How Enter edits a settings row.
pub(crate) enum RowKind {
    /// Cycle through these values in place, firing `on_change` with the next
    /// one. Used for bools and small enums.
    Cycle(Vec<String>),
    /// Open a child submenu (a picker, a text editor, or a toggle list). The
    /// widget fires `on_open` with the row id and current value; the host
    /// builds the submenu.
    Submenu,
}

/// One editable settings row.
pub(crate) struct SettingRow {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) value: String,
    pub(crate) description: String,
    pub(crate) kind: RowKind,
    /// Project mode: the value is inherited from the user layer (rendered
    /// muted, and the clear chord is inert on it).
    pub(crate) inherited: bool,
    /// Project mode: the inherited value a clear reverts this row to. The
    /// widget applies it optimistically and hands it to the host so the live
    /// effect reverts to the same value. Unused in the user window.
    pub(crate) clear_to: String,
}

/// The model shared between the widget, the row builder, and the filter
/// callback.
struct SettingListState {
    rows: Vec<SettingRow>,
    /// Indices into `rows`, filtered best-first by the query.
    visible: Vec<usize>,
    query: String,
    matcher: vaxis::fuzzy::FuzzyMatcher,
    /// Column width the value is aligned against, from the widest label.
    label_width: usize,
}

/// Builds one banded `label  value` row per visible index.
struct SettingRowBuilder {
    state: Rc<RefCell<SettingListState>>,
    styles: Rc<RefCell<SelectStyles>>,
    list: Weak<RefCell<ListView>>,
}

impl Builder for SettingRowBuilder {
    fn item_at_idx(&self, idx: usize, cursor: usize) -> Option<WidgetRef> {
        let state = self.state.borrow();
        let &row_idx = state.visible.get(idx)?;
        let styles = self.styles.borrow();
        let content = build_setting_row(
            &state.rows[row_idx],
            idx == cursor,
            state.label_width,
            &styles,
        );
        let id = state.rows[row_idx].id.clone();
        let state = Rc::clone(&self.state);
        let list = Weak::clone(&self.list);
        Some(Rc::new(RefCell::new(SelectableRow::new(
            content,
            move || {
                let Some(list) = list.upgrade() else {
                    return false;
                };
                let state = state.borrow();
                let Some(position) = state.visible.iter().position(|&i| state.rows[i].id == id)
                else {
                    return false;
                };
                list.borrow_mut().cursor = u32::try_from(position).expect("position fits u32");
                true
            },
        ))))
    }
}

/// Cap on the reserved description-panel height, in wrapped lines. Long
/// descriptions truncate rather than shrink the list to nothing.
const MAX_DESC_PANEL_HEIGHT: u16 = 4;

/// Minimum list rows kept visible when a description panel is reserved. Below
/// this the panel is dropped so a cramped overlay still shows the list.
const MIN_LIST_ROWS: u16 = 2;

/// The project-window legend explaining the dim/regular override cue. Rendered
/// as the bottommost body row in project mode only. Global windows have no
/// override concept, so they never show it.
const SETTINGS_OVERRIDE_LEGEND: &str =
    "Dim rows use your user settings. Regular rows are overridden for this project.";

/// Wrapped height of `text` soft-wrapped to `width`, capped at `cap`. Used to
/// size the description panel. Style does not affect wrapping, so this measures
/// with the default style.
fn wrapped_height(ctx: &DrawContext, text: &str, width: u16, cap: u16) -> u16 {
    if text.is_empty() || width == 0 || cap == 0 {
        return 0;
    }
    let mut rich = RichText::new(vec![TextSpan {
        text: text.to_string(),
        ..TextSpan::default()
    }]);
    rich.softwrap = true;
    let measure_ctx = ctx.with_constraints(
        Size {
            width: 0,
            height: 0,
        },
        MaxSize {
            width: Some(width),
            height: Some(cap),
        },
    );
    rich.draw(&measure_ctx).size.height
}

/// Render one settings row: the aligned `label  value` primary columns. On the
/// cursored row every cell carries the band background. Both windows lay out
/// identically, with the label starting at col 0. The dim-vs-regular styling
/// is what distinguishes an inherited row from an override. The row's
/// description is not shown inline. The widget draws the cursored row's
/// description in a panel below the list.
fn build_setting_row(
    row: &SettingRow,
    selected: bool,
    label_width: usize,
    styles: &SelectStyles,
) -> WidgetRef {
    let band = selected.then_some(styles.selected_bg);
    let tint = |mut style: Style| -> Style {
        if let Some(bg) = band {
            style.bg = bg;
        }
        style
    };
    let span = |text: String, style: Style| TextSpan {
        text,
        style,
        ..TextSpan::default()
    };
    // Inherited project rows read muted so the override rows stand out.
    let primary = if row.inherited {
        styles.secondary
    } else {
        styles.label
    };
    let spans = vec![
        span(format!("{:<label_width$}  ", row.label), tint(primary)),
        span(row.value.clone(), tint(primary)),
    ];
    let mut rich = RichText::new(spans);
    rich.softwrap = false;
    rich.width_basis = WidthBasis::Parent;
    if let Some(bg) = band {
        rich.base_style = Style {
            bg,
            ..Style::default()
        };
    }
    let widget: WidgetRef = Rc::new(RefCell::new(rich));
    widget
}

/// Recompute the filtered view without changing its selection or scroll.
fn apply_setting_filter(state: &mut SettingListState, list: &mut ListView) {
    let SettingListState {
        rows,
        visible,
        query,
        matcher,
        ..
    } = state;
    *visible = matcher
        .filter(rows.iter().enumerate(), query, |(_, row)| {
            row.label.as_str()
        })
        .into_iter()
        .map(|(i, _)| i)
        .collect();
    list.item_count = Some(u32::try_from(visible.len()).expect("row count fits u32"));
}

/// Selected-row info cloned out so callbacks can run without holding a state
/// borrow.
struct SelectedRow {
    id: String,
    value: String,
    clear_to: String,
    cycle: Option<Vec<String>>,
}

/// A navigable, filterable list of editable settings rows. See the module
/// docs for the edit flow.
pub(crate) struct SettingList {
    /// The filter input behind the [`FILTER_MARKER`] prompt marker, drawn on
    /// the top row. Its inner field is the focus target and owns the query
    /// text and its `on_change`.
    prompt: PromptInput,
    /// The row list, shared with `bars` (which draws it) so event handling and
    /// the value accessors drive the same list the thumb reflects.
    list: Rc<RefCell<ListView>>,
    /// Scroll bars wrapping the list (sharing its `Rc` via `bars.view`) for the
    /// vertical thumb. The horizontal bar is off (a settings list has no
    /// horizontal axis), and `ScrollBars` draws the thumb only while the list
    /// overflows its slot.
    bars: Rc<RefCell<ScrollBars<ListView>>>,
    state: Rc<RefCell<SettingListState>>,
    styles: Rc<RefCell<SelectStyles>>,
    project_mode: bool,
    /// A pending or unconfirmed save pauses edits until it finishes or the
    /// window is reopened. Navigation and closing remain available.
    edit_notice: RefCell<Option<String>>,
    // One optimistic edit per window, restored only on a definite refusal.
    edit_before: RefCell<Option<(String, String, bool)>>,
    host_hint: RefCell<Option<String>>,
    load_notice: RefCell<Option<String>>,
    /// Fires on Enter over a [`RowKind::Cycle`] row with `(id, next_value)`.
    pub(crate) on_change: Option<Box<dyn FnMut(&mut EventContext, &str, &str)>>,
    /// Fires on Enter over a [`RowKind::Submenu`] row with `(id, value)`.
    pub(crate) on_open: Option<Box<dyn FnMut(&mut EventContext, &str, &str)>>,
    /// Fires on the clear chord with `(id, inherited_value)`. In project mode
    /// the widget first reverts the override's display. Other lists own the
    /// clear's meaning and update their rows after the host accepts it.
    pub(crate) on_clear: Option<Box<dyn FnMut(&mut EventContext, &str, &str)>>,
    /// Fires on Escape.
    pub(crate) on_close: Option<Box<dyn FnMut(&mut EventContext)>>,
}

impl SettingList {
    pub(crate) fn new(
        rows: Vec<SettingRow>,
        styles: SelectStyles,
        project_mode: bool,
    ) -> SettingList {
        let label_width = rows
            .iter()
            .map(|r| r.label.chars().count())
            .max()
            .unwrap_or(0);
        let state = Rc::new(RefCell::new(SettingListState {
            rows,
            visible: Vec::new(),
            query: String::new(),
            matcher: vaxis::fuzzy::FuzzyMatcher::new(),
            label_width,
        }));
        let styles = Rc::new(RefCell::new(styles));
        let mut list_view = ListView::new(Source::default());
        list_view.draw_cursor = false;
        // Wrap the list in scroll bars for the vertical thumb. The bars own the
        // list behind their shared `view` handle, which we keep a clone of for
        // the widget's own accessors and event handling.
        let bars = ScrollBars::new(list_view);
        bars.borrow_mut().draw_horizontal_scrollbar = false;
        let list = Rc::clone(&bars.borrow().view);
        list.borrow_mut().children = Source::Builder(Box::new(SettingRowBuilder {
            state: Rc::clone(&state),
            styles: Rc::clone(&styles),
            list: Rc::downgrade(&list),
        }));
        apply_setting_filter(&mut state.borrow_mut(), &mut list.borrow_mut());
        let prompt = PromptInput::new(FILTER_MARKER, styles.borrow().marker);
        {
            let state = Rc::clone(&state);
            let list = Rc::clone(&list);
            prompt.set_on_change(move |ctx, text| {
                let mut state = state.borrow_mut();
                state.query = text.to_string();
                let mut list = list.borrow_mut();
                apply_setting_filter(&mut state, &mut list);
                list.jump_to_item(0);
                ctx.redraw = true;
            });
        }
        SettingList {
            prompt,
            list,
            bars,
            state,
            styles,
            project_mode,
            edit_notice: RefCell::new(None),
            edit_before: RefCell::new(None),
            host_hint: RefCell::new(None),
            load_notice: RefCell::new(None),
            on_change: None,
            on_open: None,
            on_clear: None,
            on_close: None,
        }
    }

    pub(crate) fn focus_target(&self) -> WidgetRef {
        self.prompt.focus_target()
    }

    /// Clear the action filter and return to the first row without moving focus.
    pub(crate) fn clear_filter(&self) {
        self.prompt.clear();
        let mut state = self.state.borrow_mut();
        state.query.clear();
        let mut list = self.list.borrow_mut();
        apply_setting_filter(&mut state, &mut list);
        list.jump_to_item(0);
    }

    /// Replace the row styles (a runtime theme swap).
    pub(crate) fn set_styles(&self, styles: SelectStyles) {
        *self.styles.borrow_mut() = styles;
    }

    /// Set a row's displayed value (an optimistic edit, or a host correction
    /// after a failed apply). No-op for an unknown id.
    pub(crate) fn set_value(&self, id: &str, value: &str) {
        let mut state = self.state.borrow_mut();
        if let Some(row) = state.rows.iter_mut().find(|r| r.id == id) {
            self.edit_before
                .borrow_mut()
                .get_or_insert_with(|| (row.id.clone(), row.value.clone(), row.inherited));
            row.value = value.to_string();
        }
    }

    /// Mark a row inherited (project mode), after a clear reverts it.
    pub(crate) fn set_inherited(&self, id: &str, inherited: bool) {
        let mut state = self.state.borrow_mut();
        if let Some(row) = state.rows.iter_mut().find(|r| r.id == id) {
            row.inherited = inherited;
        }
    }

    /// Replace the whole row set (an async fill once discovery lands),
    /// recompute the label column width, and re-apply the active filter.
    ///
    /// Safe to call while the window is open and focused: it keeps the filter
    /// field and list widgets, so focus survives, and resets the list cursor
    /// to the top exactly as construction does. The recompute of
    /// `label_width` and the filter re-derivation mirror [`SettingList::new`]
    /// and [`apply_setting_filter`].
    pub(crate) fn set_rows(&self, rows: Vec<SettingRow>) {
        let mut state = self.state.borrow_mut();
        state.label_width = rows
            .iter()
            .map(|r| r.label.chars().count())
            .max()
            .unwrap_or(0);
        state.rows = rows;
        let mut list = self.list.borrow_mut();
        apply_setting_filter(&mut state, &mut list);
        list.jump_to_item(0);
    }

    /// Add independently loaded rows without replacing an edit or moving the
    /// selection in the rows already on screen.
    pub(crate) fn merge_rows(&self, rows: Vec<SettingRow>) {
        let selected = self.selected().map(|row| row.id);
        let mut state = self.state.borrow_mut();
        for row in rows {
            if let Some(existing) = state.rows.iter_mut().find(|existing| existing.id == row.id) {
                *existing = row;
            } else {
                state.rows.push(row);
            }
        }
        drop(state);
        self.refilter_preserving_selection(selected);
    }

    /// Replace live rows without moving selection when its row still exists.
    /// The filter field and scroll position remain owned by the list.
    pub(crate) fn replace_rows(&self, rows: Vec<SettingRow>) {
        let selected = self.selected().map(|row| row.id);
        self.state.borrow_mut().rows = rows;
        self.refilter_preserving_selection(selected);
    }

    fn refilter_preserving_selection(&self, selected: Option<String>) {
        let mut state = self.state.borrow_mut();
        state.label_width = state
            .rows
            .iter()
            .map(|row| row.label.chars().count())
            .max()
            .unwrap_or(0);
        let mut list = self.list.borrow_mut();
        apply_setting_filter(&mut state, &mut list);
        if let Some(position) =
            selected.and_then(|id| state.visible.iter().position(|&i| state.rows[i].id == id))
        {
            let cursor = u32::try_from(position).expect("row count fits u32");
            if list.cursor != cursor {
                list.cursor = cursor;
                list.ensure_scroll();
            }
        } else {
            // A vanished action must not silently select whichever different
            // action inherited its position (for example Pause becoming Resume).
            list.cursor = 0;
            list.ensure_scroll();
        }
    }

    pub(crate) fn host_hint(&self, hint: String) {
        *self.host_hint.borrow_mut() = Some(hint);
    }

    pub(crate) fn load_notice(&self, notice: Option<String>) {
        *self.load_notice.borrow_mut() = notice;
    }

    fn footer_text(&self) -> String {
        let mut lines = Vec::new();
        if self.project_mode {
            lines.push(SETTINGS_OVERRIDE_LEGEND.to_string());
        }
        lines.extend(self.host_hint.borrow().iter().cloned());
        lines.extend(self.load_notice.borrow().iter().cloned());
        lines.join("\n")
    }

    /// A row's current displayed value.
    #[cfg(test)]
    pub(crate) fn value_of(&self, id: &str) -> Option<String> {
        self.state
            .borrow()
            .rows
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.value.clone())
    }

    pub(crate) fn begin_save(&self) -> bool {
        let mut notice = self.edit_notice.borrow_mut();
        if notice.is_some() {
            return false;
        }
        *notice = Some("Saving…".into());
        true
    }

    pub(crate) fn finish_save(&self, confirmed: bool) {
        if confirmed {
            self.edit_before.borrow_mut().take();
        }
        *self.edit_notice.borrow_mut() = (!confirmed)
            .then(|| "The change may not have been saved. Reopen settings to check.".into());
    }

    /// A refusal before mutation leaves the previous value known and editable.
    pub(crate) fn reject_save(&self) {
        if let Some((id, value, inherited)) = self.edit_before.borrow_mut().take()
            && let Some(row) = self
                .state
                .borrow_mut()
                .rows
                .iter_mut()
                .find(|row| row.id == id)
        {
            row.value = value;
            row.inherited = inherited;
        }
        *self.edit_notice.borrow_mut() = None;
    }

    /// The cursored row's id, value, and (for a cycle row) its value cycle.
    fn selected(&self) -> Option<SelectedRow> {
        let cursor = usize::try_from(self.list.borrow().cursor).expect("cursor fits usize");
        let state = self.state.borrow();
        let &row_idx = state.visible.get(cursor)?;
        let row = &state.rows[row_idx];
        Some(SelectedRow {
            id: row.id.clone(),
            value: row.value.clone(),
            clear_to: row.clear_to.clone(),
            cycle: match &row.kind {
                RowKind::Cycle(values) => Some(values.clone()),
                RowKind::Submenu => None,
            },
        })
    }

    /// The cursored row's description, for the below-list panel. Empty when
    /// the row carries no description (or there is no cursored row).
    fn selected_description(&self) -> String {
        if let Some(notice) = &*self.edit_notice.borrow() {
            return notice.clone();
        }
        let cursor = usize::try_from(self.list.borrow().cursor).expect("cursor fits usize");
        let state = self.state.borrow();
        state
            .visible
            .get(cursor)
            .map(|&i| state.rows[i].description.clone())
            .unwrap_or_default()
    }

    /// Whether the cursored row is a project override (clearable).
    fn selected_is_override(&self) -> bool {
        let cursor = usize::try_from(self.list.borrow().cursor).expect("cursor fits usize");
        let state = self.state.borrow();
        state
            .visible
            .get(cursor)
            .map(|&i| !state.rows[i].inherited)
            .unwrap_or(false)
    }

    /// The tallest wrapped description across the filtered rows, capped at
    /// [`MAX_DESC_PANEL_HEIGHT`]. Sizing the panel to the max (not just the
    /// cursored row) keeps the list from shifting as the cursor moves.
    fn description_panel_height(&self, ctx: &DrawContext, width: u16) -> u16 {
        if width == 0 {
            return 0;
        }
        let state = self.state.borrow();
        let mut max = self.edit_notice.borrow().as_ref().map_or(0, |notice| {
            wrapped_height(ctx, notice, width, MAX_DESC_PANEL_HEIGHT)
        });
        for &row_idx in &state.visible {
            let desc = &state.rows[row_idx].description;
            max = max.max(wrapped_height(ctx, desc, width, MAX_DESC_PANEL_HEIGHT));
            if max >= MAX_DESC_PANEL_HEIGHT {
                return MAX_DESC_PANEL_HEIGHT;
            }
        }
        max
    }
}

/// The value after `current` in `values`, wrapping around. Falls back to the
/// first value when `current` isn't in the set.
fn next_cycle_value(values: &[String], current: &str) -> String {
    match values.iter().position(|v| v == current) {
        Some(pos) => values[(pos + 1) % values.len()].clone(),
        None => values.first().cloned().unwrap_or_default(),
    }
}

impl Widget for SettingList {
    fn draw(&mut self, ctx: &DrawContext) -> Surface {
        let size = ctx.max.size();
        let mut surface = Surface::with_size(size);
        let filter_ctx = ctx.with_constraints(
            Size {
                width: 0,
                height: 0,
            },
            MaxSize {
                width: Some(size.width),
                height: Some(1),
            },
        );
        // Keep the marker tinted with the live styles so a theme swap
        // re-colors it without rebuilding the prompt. Drawn directly (like
        // `bars`) rather than via `draw_widget`: the prompt's own identity is
        // unused, the focus target is the field it stamps inside.
        self.prompt.marker_style = self.styles.borrow().marker;
        surface.children.push(SubSurface {
            origin: RelativePoint { row: 0, col: 0 },
            surface: self.prompt.draw(&filter_ctx),
            z_index: 0,
        });
        // Reserve a description panel below the list: a blank separator plus
        // the tallest wrapped description across the filtered rows. Wrapped to
        // `size.width - 4` and drawn at col 2 so each line is indented 2, the
        // block matches `aj`.
        let desc_width = size.width.saturating_sub(4);
        let panel_height = self.description_panel_height(ctx, desc_width);
        let reserved = if panel_height > 0 {
            1 + panel_height
        } else {
            0
        };
        // Keep at least a couple of list rows. On a cramped overlay we drop
        // the panel rather than starve the list.
        //
        // Ownership and loading feedback stay visible independently of the
        // filter. Leave room for navigating even when the footer wraps.
        let footer = self.footer_text();
        let footer_cap = size.height.saturating_sub(2 + reserved + MIN_LIST_ROWS);
        let legend_height = wrapped_height(ctx, &footer, desc_width, footer_cap);
        let below_list = reserved + legend_height;
        let (list_height, show_panel, show_legend) = {
            let with_below = size.height.saturating_sub(2 + below_list);
            if below_list > 0 && with_below >= MIN_LIST_ROWS {
                (with_below, reserved > 0, legend_height > 0)
            } else {
                (size.height.saturating_sub(2), false, false)
            }
        };
        if list_height > 0 {
            let list_ctx = ctx.with_constraints(
                Size {
                    width: 0,
                    height: 0,
                },
                MaxSize {
                    width: Some(size.width),
                    height: Some(list_height),
                },
            );
            // Tint the thumb from the live styles so a theme swap (via
            // `set_styles`) is reflected without rebuilding the bars.
            // `ScrollBars` draws the inner list (stamping its identity
            // for wheel/key routing) and always reserves the rightmost
            // list column, whether or not a thumb is currently drawn.
            // The thumb glyph itself appears only while the list
            // overflows its slot. This list's `scrollbar_thumb`
            // resolves to the `Muted` token (`select_styles_from_theme`).
            // The content, usage, and task-output overlays tint through
            // this same shared `crate::scroll::apply_thumb_style`, each
            // fed its own thumb style, so their thumbs pick up the same
            // treatment.
            let bars_surface = {
                let mut bars = self.bars.borrow_mut();
                crate::scroll::apply_thumb_style(&mut bars, self.styles.borrow().scrollbar_thumb);
                bars.draw(&list_ctx)
            };
            surface.children.push(SubSurface {
                origin: RelativePoint { row: 2, col: 0 },
                surface: bars_surface,
                z_index: 0,
            });
        }
        if show_panel {
            let desc = self.selected_description();
            if !desc.is_empty() {
                let panel_ctx = ctx.with_constraints(
                    Size {
                        width: 0,
                        height: 0,
                    },
                    MaxSize {
                        width: Some(desc_width),
                        height: Some(panel_height),
                    },
                );
                let mut rich = RichText::new(vec![TextSpan {
                    text: desc,
                    style: self.styles.borrow().secondary,
                    ..TextSpan::default()
                }]);
                rich.softwrap = true;
                let widget: WidgetRef = Rc::new(RefCell::new(rich));
                surface.children.push(SubSurface {
                    origin: RelativePoint {
                        row: i32::from(2 + list_height + 1),
                        col: 2,
                    },
                    surface: draw_widget(&widget, &panel_ctx),
                    z_index: 0,
                });
            }
        }
        if show_legend {
            // The footer follows the description panel and shares its indent.
            let legend_ctx = ctx.with_constraints(
                Size {
                    width: 0,
                    height: 0,
                },
                MaxSize {
                    width: Some(desc_width),
                    height: Some(legend_height),
                },
            );
            let mut rich = RichText::new(vec![TextSpan {
                text: footer,
                style: self.styles.borrow().secondary,
                ..TextSpan::default()
            }]);
            rich.softwrap = true;
            let widget: WidgetRef = Rc::new(RefCell::new(rich));
            surface.children.push(SubSurface {
                origin: RelativePoint {
                    row: i32::from(2 + list_height + reserved),
                    col: 2,
                },
                surface: draw_widget(&widget, &legend_ctx),
                z_index: 0,
            });
        }
        surface
    }

    fn capture_event(&mut self, ctx: &mut EventContext, event: &Event) {
        let Event::KeyPress(key) = event else {
            return;
        };
        if key.matches(Key::ESCAPE, Modifiers::empty()) {
            if let Some(cb) = self.on_close.as_mut() {
                cb(ctx);
            }
            ctx.consume_and_redraw();
            return;
        }
        if self.edit_notice.borrow().is_some()
            && (action_matches(key, ACTION_SETTINGS_CLEAR)
                || key.matches(Key::ENTER, Modifiers::empty())
                || key.matches(u32::from('j'), Modifiers::CTRL))
        {
            ctx.consume_and_redraw();
            return;
        }
        if self.on_clear.is_some() && action_matches(key, ACTION_SETTINGS_CLEAR) {
            if (!self.project_mode || self.selected_is_override())
                && let Some(sel) = self.selected()
            {
                if self.project_mode {
                    self.set_value(&sel.id, &sel.clear_to);
                    self.set_inherited(&sel.id, true);
                }
                if let Some(cb) = self.on_clear.as_mut() {
                    cb(ctx, &sel.id, &sel.clear_to);
                }
            }
            ctx.consume_and_redraw();
            return;
        }
        if key.matches(Key::ENTER, Modifiers::empty())
            || key.matches(u32::from('j'), Modifiers::CTRL)
        {
            if let Some(sel) = self.selected() {
                match sel.cycle {
                    // A non-empty cycle set advances in place and fires the
                    // change. An empty set is an inert placeholder row (the
                    // skills window's loading and "no skills" states), so Enter
                    // neither changes a value nor fires a spurious `on_change`.
                    Some(values) if !values.is_empty() => {
                        let next = next_cycle_value(&values, &sel.value);
                        self.set_value(&sel.id, &next);
                        // Optimistically mark the row overridden so the
                        // dim/regular cue flips with the value: an edited row
                        // is now set on the current layer, not inherited. A
                        // no-op in the user window (rows are never inherited).
                        self.set_inherited(&sel.id, false);
                        if let Some(cb) = self.on_change.as_mut() {
                            cb(ctx, &sel.id, &next);
                        }
                    }
                    Some(_) => {}
                    None => {
                        if let Some(cb) = self.on_open.as_mut() {
                            cb(ctx, &sel.id, &sel.value);
                        }
                    }
                }
            }
            ctx.consume_and_redraw();
            return;
        }
        self.list.borrow_mut().navigate_single_line(ctx, key);
    }

    fn wants_events(&self) -> bool {
        true
    }
}

// ============================================================================
// TextEditOverlay: a one-line editor submenu
// ============================================================================

/// A one-line text editor submenu (for `model_url` and the compaction
/// numbers). Enter submits the trimmed value, Esc cancels.
pub(crate) struct TextEditOverlay {
    field: Rc<RefCell<TextField>>,
    pub(crate) on_cancel: Option<Box<dyn FnMut(&mut EventContext)>>,
}

impl TextEditOverlay {
    pub(crate) fn new(current: &str) -> TextEditOverlay {
        let field = Rc::new(RefCell::new(TextField::new()));
        field.borrow_mut().insert_slice_at_cursor(current);
        TextEditOverlay {
            field,
            on_cancel: None,
        }
    }

    pub(crate) fn focus_target(&self) -> WidgetRef {
        to_widget_ref(Rc::clone(&self.field))
    }

    /// Install the submit handler. Fires on Enter with the trimmed value.
    pub(crate) fn set_on_submit(&self, on_submit: Box<dyn FnMut(&mut EventContext, &str)>) {
        // Wrap so the callback sees the trimmed value, matching the config
        // vocabulary the apply path parses.
        let mut on_submit = on_submit;
        self.field.borrow_mut().on_submit = Some(Box::new(move |ctx, text| {
            on_submit(ctx, text.trim());
        }));
    }

    /// Install a submit handler that preserves significant leading and trailing
    /// whitespace and retains the draft on submit, for fields whose values can
    /// be refused by validation rather than closing the editor.
    pub(crate) fn set_on_submit_raw(&self, on_submit: Box<dyn FnMut(&mut EventContext, &str)>) {
        let mut field = self.field.borrow_mut();
        field.clear_on_submit = false;
        field.on_submit = Some(on_submit);
    }
}

impl Widget for TextEditOverlay {
    fn draw(&mut self, ctx: &DrawContext) -> Surface {
        let size = ctx.max.size();
        let mut surface = Surface::with_size(size);
        let field_ctx = ctx.with_constraints(
            Size {
                width: 0,
                height: 0,
            },
            MaxSize {
                width: Some(size.width),
                height: Some(1),
            },
        );
        surface.children.push(SubSurface {
            origin: RelativePoint { row: 0, col: 0 },
            surface: draw_widget(&to_widget_ref(Rc::clone(&self.field)), &field_ctx),
            z_index: 0,
        });
        surface
    }

    fn capture_event(&mut self, ctx: &mut EventContext, event: &Event) {
        let Event::KeyPress(key) = event else {
            return;
        };
        if key.matches(Key::ESCAPE, Modifiers::empty()) {
            if let Some(cb) = self.on_cancel.as_mut() {
                cb(ctx);
            }
            ctx.consume_and_redraw();
        }
    }

    fn wants_events(&self) -> bool {
        true
    }
}

// ============================================================================
// Settings window: schema-driven rows and the open path
// ============================================================================

/// The live values a settings window opens with. Strings use the same
/// canonical vocabulary the host's apply path parses.
pub(crate) struct SettingsValues {
    oracle_model: String,
    model: String,
    values: std::collections::BTreeMap<String, String>,
}

impl SettingsValues {
    #[cfg(test)]
    pub(crate) fn from_config(config: &Config) -> Self {
        Self::from_values(aj_app::settings::schema_values(config))
    }

    pub(crate) fn from_values(values: std::collections::BTreeMap<String, String>) -> Self {
        let model = |api: &str, name: &str| {
            format!(
                "{}/{}",
                values.get(api).map(String::as_str).unwrap_or("<unset>"),
                values.get(name).map(String::as_str).unwrap_or("<unset>")
            )
        };
        Self {
            model: model("model_api", "model_name"),
            oracle_model: model("oracle_model_api", "oracle_model_name"),
            values,
        }
    }
}

/// Variant list of a [`ValueKind::Enum`] option, in schema order.
fn enum_values(option: &aj_conf::ConfigOption) -> Vec<String> {
    match option.kind {
        ValueKind::Enum(variants) => variants.iter().map(|v| v.to_string()).collect(),
        _ => Vec::new(),
    }
}

/// Whether the project layer sets the option(s) a settings row stands for.
/// The model row folds `model_api` + `model_name`, so it is set when either
/// is.
fn row_is_project_set(row_id: &str, set_keys: &BTreeSet<String>) -> bool {
    if row_id == MODEL_SETTING_ID {
        set_keys.contains("model_api") || set_keys.contains("model_name")
    } else if row_id == "oracle_model" {
        set_keys.contains("oracle_model_api") || set_keys.contains("oracle_model_name")
    } else {
        set_keys.contains(row_id)
    }
}

/// Parse a `", "`-joined name list back into a set.
fn split_names(joined: &str) -> BTreeSet<String> {
    joined
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// The `(value, kind)` for one schema option, or `None` to skip it
/// (`model_name`, folded into the model row). `bool`/enum options cycle in
/// place; the rest open a submenu.
fn row_value_kind(
    name: &str,
    values: &SettingsValues,
    option: &aj_conf::ConfigOption,
) -> Option<(String, RowKind)> {
    let raw = values.values.get(name)?;
    let value = if raw == "<unset>" {
        match name {
            "thinking" | "oracle_thinking" => "off",
            "speed" => UNSET_VALUE,
            "thinking_display" | "verbosity" | "oracle_verbosity" => UNSET_VALUE,
            "theme" => "light",
            _ => "",
        }
        .to_string()
    } else {
        raw.clone()
    };
    Some(match name {
        "oracle_model_api" => (values.oracle_model.clone(), RowKind::Submenu),
        "oracle_model_name" => return None,
        "model_api" => (values.model.clone(), RowKind::Submenu),
        "model_name" => return None,
        "thinking" | "oracle_thinking" => (value, RowKind::Submenu),
        "thinking_display" | "verbosity" | "oracle_verbosity" => {
            let mut choices = vec![UNSET_VALUE.to_string()];
            choices.extend(enum_values(option));
            (value, RowKind::Cycle(choices))
        }
        _ => (
            value,
            match option.kind {
                ValueKind::Bool => bool_cycle(),
                ValueKind::Enum(_) => RowKind::Cycle(enum_values(option)),
                _ => RowKind::Submenu,
            },
        ),
    })
}

fn bool_cycle() -> RowKind {
    RowKind::Cycle(vec!["true".to_string(), "false".to_string()])
}

/// The row id a schema option maps to (the model pair folds to one row).
fn row_id_for(option_name: &str) -> &str {
    match option_name {
        "model_api" => MODEL_SETTING_ID,
        "oracle_model_api" => "oracle_model",
        other => other,
    }
}

/// Build one row per [`Config::OPTIONS`] entry (folding the model pair). In
/// project mode `inherited` marks the rows the project does not set, and
/// `clear_to` carries the inherited value a clear reverts to.
fn build_setting_rows(
    values: &SettingsValues,
    inherited: &SettingsValues,
    project_mode: bool,
    set_keys: &BTreeSet<String>,
) -> Vec<SettingRow> {
    let mut rows = Vec::new();
    for option in Config::OPTIONS {
        let Some((value, kind)) = row_value_kind(option.name, values, option) else {
            continue;
        };
        let id = row_id_for(option.name).to_string();
        let clear_to = row_value_kind(option.name, inherited, option)
            .map(|(v, _)| v)
            .unwrap_or_default();
        rows.push(SettingRow {
            id: id.clone(),
            label: id,
            value,
            description: aj_app::settings::option_description(option),
            kind,
            inherited: project_mode && !row_is_project_set(row_id_for(option.name), set_keys),
            clear_to,
        });
    }
    rows
}

/// Pick-list rows for the theme catalog, current one tagged `(current)`.
fn theme_items(names: &[String], current: &str) -> Vec<SelectItem> {
    names
        .iter()
        .map(|name| {
            let label = if name == current {
                format!("{name} (current)")
            } else {
                name.clone()
            };
            SelectItem::new(label, name.clone())
        })
        .collect()
}

/// The catalog snapshot, theme names, and toggle-name sets a settings window's
/// submenus need. Held together so the on-open handler carries one bundle.
pub(crate) struct SettingsCatalogs {
    pub(crate) owner: crate::interactive::SettingsOwner,
    pub(crate) models: Arc<Vec<ModelInfo>>,
    pub(crate) themes: Vec<String>,
    pub(crate) tools: Vec<String>,
    pub(crate) skills: Vec<String>,
}

/// Fill an existing settings window targeting `target`, preserving its filter
/// and focus. `values` are the current displayed values,
/// `inherited` the user-layer values a project clear reverts to, and
/// `set_keys` the option names the project layer sets (empty for user).
#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_settings(
    stack: &Rc<RefCell<OverlayStack>>,
    editor: &WidgetRef,
    chrome: &OverlayChrome,
    activity: &Rc<RefCell<Vec<SelectorActivity>>>,
    target: ConfigTarget,
    values: SettingsValues,
    inherited: SettingsValues,
    set_keys: BTreeSet<String>,
    mut catalogs: SettingsCatalogs,
    list: &SkillsFill,
) {
    let project_mode = target == ConfigTarget::Project;
    let mut rows = build_setting_rows(&values, &inherited, project_mode, &set_keys);
    if catalogs.owner.is_remote() {
        for row in &mut rows {
            if !aj_app::settings::is_presentation(&row.id) {
                row.label.push_str(" *");
            }
        }
    }
    list.borrow().merge_rows(rows);
    catalogs.owner.bind_rows(list);
    let owner = catalogs.owner.clone();
    let clear_owner = owner.clone();
    {
        let mut l = list.borrow_mut();
        // Cycle edits: stage the change for the host to persist.
        let activity_change = Rc::clone(activity);
        l.on_change = Some(Box::new(move |_ctx, id, value| {
            activity_change
                .borrow_mut()
                .push(SelectorActivity::SettingChange {
                    owner: owner.clone(),
                    target,
                    id: id.to_string(),
                    value: value.to_string(),
                });
        }));
        // Submenu edits: build the matching child overlay.
        let stack_open = Rc::clone(stack);
        let editor_open = Rc::clone(editor);
        let chrome_open = chrome.clone();
        let activity_open = Rc::clone(activity);
        let list_open = Rc::downgrade(list);
        // Dispatch already borrows the widget. Read its shared row state instead.
        let state_open = Rc::clone(&l.state);
        l.on_open = Some(Box::new(move |ctx, id, value| {
            let Some(list_open) = list_open.upgrade() else {
                return;
            };
            let model_row = if id == "oracle_thinking" {
                "oracle_model"
            } else {
                MODEL_SETTING_ID
            };
            let selected = state_open
                .borrow()
                .rows
                .iter()
                .find(|row| row.id == model_row)
                .map(|row| row.value.clone());
            let model = selected
                .as_deref()
                .and_then(|value| value.split_once('/'))
                .and_then(|(provider, id)| {
                    catalogs
                        .models
                        .iter()
                        .find(|model| model.provider == provider && model.id == id)
                });
            let supported = model
                .map(thinking_levels_for)
                .unwrap_or_else(|| THINKING_LEVELS.iter().collect());
            open_setting_submenu(
                ctx,
                &stack_open,
                &editor_open,
                &chrome_open,
                &activity_open,
                &list_open,
                target,
                &catalogs,
                &supported,
                model,
                id,
                value,
            );
        }));
        // Project clears: the widget already reverted the row.
        if project_mode {
            let activity_clear = Rc::clone(activity);
            l.on_clear = Some(Box::new(move |_ctx, id, inherited_value| {
                activity_clear
                    .borrow_mut()
                    .push(SelectorActivity::SettingClear {
                        owner: clear_owner.clone(),
                        id: id.to_string(),
                        inherited: inherited_value.to_string(),
                    });
            }));
        }
    }
}

/// Open an empty settings window. The caller installs client rows immediately
/// and adds host rows when their background read finishes.
pub(crate) fn open_settings_loading(
    stack: &Rc<RefCell<OverlayStack>>,
    editor: &WidgetRef,
    chrome: &OverlayChrome,
    settings_ui: &Rc<RefCell<Option<SettingsUi>>>,
    target: ConfigTarget,
) -> SkillsFill {
    let project_mode = target == ConfigTarget::Project;
    let list = Rc::new(RefCell::new(SettingList::new(
        Vec::new(),
        chrome.select.clone(),
        project_mode,
    )));
    let focus = list.borrow().focus_target();
    let stack_close = Rc::clone(stack);
    let editor_close = Rc::clone(editor);
    let ui_close = Rc::clone(settings_ui);
    list.borrow_mut().on_close = Some(Box::new(move |ctx| {
        *ui_close.borrow_mut() = None;
        close_top(&stack_close, ctx, &editor_close);
    }));
    let title = if project_mode {
        "Project settings"
    } else {
        "Settings"
    };
    let window = push_window(
        stack,
        chrome,
        title,
        settings_subtitle(project_mode),
        to_widget_ref(Rc::clone(&list)),
        focus,
        OverlayPlacement::Large,
    );
    *settings_ui.borrow_mut() = Some(SettingsUi {
        list: Rc::clone(&list),
        window,
    });
    list
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_settings(
    stack: &Rc<RefCell<OverlayStack>>,
    editor: &WidgetRef,
    chrome: &OverlayChrome,
    activity: &Rc<RefCell<Vec<SelectorActivity>>>,
    settings_ui: &Rc<RefCell<Option<SettingsUi>>>,
    target: ConfigTarget,
    values: SettingsValues,
    inherited: SettingsValues,
    set_keys: BTreeSet<String>,
    catalogs: SettingsCatalogs,
) {
    let list = open_settings_loading(stack, editor, chrome, settings_ui, target);
    fill_settings(
        stack, editor, chrome, activity, target, values, inherited, set_keys, catalogs, &list,
    );
}

/// The settings window's key-hint subtitle. The project window advertises the
/// clear chord, all labels resolved from keybinding data.
fn settings_subtitle(project_mode: bool) -> String {
    let mut hint = subtitle_edit_close("edit");
    if project_mode && let Some(clear) = action_shortcut(ACTION_SETTINGS_CLEAR) {
        hint.push_str(&format!("  \u{2022}  {clear} to clear"));
    }
    hint
}

/// Build and push the submenu for the activated settings row `id`, resolving
/// its kind from the id (the settings schema is fixed). The confirm path
/// updates the parent row, stages the change, and returns to the window.
#[allow(clippy::too_many_arguments)]
fn open_setting_submenu(
    ctx: &mut EventContext,
    stack: &Rc<RefCell<OverlayStack>>,
    editor: &WidgetRef,
    chrome: &OverlayChrome,
    activity: &Rc<RefCell<Vec<SelectorActivity>>>,
    parent: &Rc<RefCell<SettingList>>,
    target: ConfigTarget,
    catalogs: &SettingsCatalogs,
    thinking_supported: &[&ThinkingOption],
    model: Option<&ModelInfo>,
    id: &str,
    value: &str,
) {
    match id {
        MODEL_SETTING_ID | "oracle_model" => {
            let current = value
                .split_once('/')
                .map(|(p, i)| (p.to_string(), i.to_string()));
            let items = model_items(&catalogs.models, current.as_ref());
            let current_key = current
                .as_ref()
                .and_then(|(p, i)| {
                    catalogs
                        .models
                        .iter()
                        .find(|m| m.provider == *p && m.id == *i)
                })
                .map(model_filter_key);
            let catalog = Arc::clone(&catalogs.models);
            open_picker_submenu(
                ctx,
                stack,
                editor,
                chrome,
                parent,
                activity,
                target,
                catalogs.owner.clone(),
                if id == "oracle_model" {
                    "Oracle model"
                } else {
                    "Select model"
                },
                id.to_string(),
                items,
                current_key,
                Box::new(move |item| {
                    catalog
                        .iter()
                        .find(|m| model_filter_key(m) == item.filter_key)
                        .map(|m| format!("{}/{}", m.provider, m.id))
                }),
            );
        }
        "thinking" | "oracle_thinking" => {
            let items = thinking_items(value, thinking_supported);
            open_picker_submenu(
                ctx,
                stack,
                editor,
                chrome,
                parent,
                activity,
                target,
                catalogs.owner.clone(),
                if id == "oracle_thinking" {
                    "Oracle thinking effort"
                } else {
                    "Thinking effort"
                },
                id.to_string(),
                items,
                Some(value.to_string()),
                Box::new(|item| Some(item.filter_key.clone())),
            );
        }
        "speed" => {
            let mut items = speed_items(value, model);
            items.push(SelectItem::new("Named mode…", "").with_description(
                "Enter a speed identifier for the shared Main and Oracle preference.",
            ));
            open_picker_submenu(
                ctx,
                stack,
                editor,
                chrome,
                parent,
                activity,
                target,
                catalogs.owner.clone(),
                "Speed",
                id.to_string(),
                items,
                Some(value.to_string()),
                Box::new(|item| Some(item.filter_key.clone())),
            );
        }
        "theme" => {
            let items = theme_items(&catalogs.themes, value);
            open_picker_submenu(
                ctx,
                stack,
                editor,
                chrome,
                parent,
                activity,
                target,
                catalogs.owner.clone(),
                "Theme",
                id.to_string(),
                items,
                Some(value.to_string()),
                Box::new(|item| Some(item.filter_key.clone())),
            );
        }
        "disabled_tools" => open_toggles_submenu(
            ctx,
            stack,
            editor,
            chrome,
            parent,
            activity,
            target,
            catalogs.owner.clone(),
            "Disabled tools",
            id.to_string(),
            &catalogs.tools,
            value,
        ),
        "disabled_skills" => open_toggles_submenu(
            ctx,
            stack,
            editor,
            chrome,
            parent,
            activity,
            target,
            catalogs.owner.clone(),
            "Disabled skills",
            id.to_string(),
            &catalogs.skills,
            value,
        ),
        // Everything else edits as free-form text (model_url, the compaction
        // numbers).
        _ => open_text_submenu(
            ctx,
            stack,
            editor,
            chrome,
            parent,
            activity,
            target,
            catalogs.owner.clone(),
            id.to_string(),
            value,
        ),
    }
}

/// Push a pick-list submenu. `resolve` turns the confirmed item into the value
/// to commit (a model row resolves `provider/id`; the rest use the filter key).
#[allow(clippy::too_many_arguments)]
fn open_picker_submenu(
    ctx: &mut EventContext,
    stack: &Rc<RefCell<OverlayStack>>,
    editor: &WidgetRef,
    chrome: &OverlayChrome,
    parent: &Rc<RefCell<SettingList>>,
    activity: &Rc<RefCell<Vec<SelectorActivity>>>,
    target: ConfigTarget,
    owner: crate::interactive::SettingsOwner,
    title: &str,
    id: String,
    items: Vec<SelectItem>,
    current_key: Option<String>,
    resolve: Box<dyn Fn(&SelectItem) -> Option<String>>,
) {
    let select = Rc::new(RefCell::new(FilterableSelect::new(
        items,
        chrome.select.clone(),
    )));
    if let Some(key) = current_key {
        select
            .borrow()
            .select_matching(|item| item.filter_key == key);
    }
    let focus = select.borrow().focus_target();
    {
        let mut sel = select.borrow_mut();
        let stack_c = Rc::clone(stack);
        let editor_c = Rc::clone(editor);
        let parent_c = Rc::clone(parent);
        let activity_c = Rc::clone(activity);
        let chrome_c = chrome.clone();
        sel.on_confirm = Some(Box::new(move |ctx, item| {
            if id == "speed" && item.filter_key.is_empty() {
                close_top(&stack_c, ctx, &editor_c);
                let current = parent_c
                    .borrow()
                    .state
                    .borrow()
                    .rows
                    .iter()
                    .find(|row| row.id == id)
                    .map(|row| row.value.clone())
                    .unwrap_or_default();
                open_text_submenu(
                    ctx,
                    &stack_c,
                    &editor_c,
                    &chrome_c,
                    &parent_c,
                    &activity_c,
                    target,
                    owner.clone(),
                    id.clone(),
                    &current,
                );
                return;
            }
            if let Some(value) = resolve(item) {
                parent_c.borrow().set_value(&id, &value);
                parent_c.borrow().set_inherited(&id, false);
                activity_c
                    .borrow_mut()
                    .push(SelectorActivity::SettingChange {
                        owner: owner.clone(),
                        target,
                        id: id.clone(),
                        value,
                    });
            }
            close_top(&stack_c, ctx, &editor_c);
        }));
        let stack_cancel = Rc::clone(stack);
        let editor_cancel = Rc::clone(editor);
        sel.on_cancel = Some(Box::new(move |ctx| {
            close_top(&stack_cancel, ctx, &editor_cancel)
        }));
    }
    push_submenu(ctx, stack, chrome, title, to_widget_ref(select), focus);
}

/// Push a one-line text-editor submenu committing the trimmed value on Enter.
#[allow(clippy::too_many_arguments)]
fn open_text_submenu(
    ctx: &mut EventContext,
    stack: &Rc<RefCell<OverlayStack>>,
    editor: &WidgetRef,
    chrome: &OverlayChrome,
    parent: &Rc<RefCell<SettingList>>,
    activity: &Rc<RefCell<Vec<SelectorActivity>>>,
    target: ConfigTarget,
    owner: crate::interactive::SettingsOwner,
    id: String,
    value: &str,
) {
    let overlay = Rc::new(RefCell::new(TextEditOverlay::new(value)));
    let focus = overlay.borrow().focus_target();
    {
        let stack_c = Rc::clone(stack);
        let editor_c = Rc::clone(editor);
        let parent_c = Rc::clone(parent);
        let activity_c = Rc::clone(activity);
        let id_submit = id.clone();
        overlay.borrow().set_on_submit(Box::new(move |ctx, text| {
            parent_c.borrow().set_value(&id_submit, text);
            parent_c.borrow().set_inherited(&id_submit, false);
            activity_c
                .borrow_mut()
                .push(SelectorActivity::SettingChange {
                    owner: owner.clone(),
                    target,
                    id: id_submit.clone(),
                    value: text.to_string(),
                });
            close_top(&stack_c, ctx, &editor_c);
        }));
        let stack_cancel = Rc::clone(stack);
        let editor_cancel = Rc::clone(editor);
        overlay.borrow_mut().on_cancel = Some(Box::new(move |ctx| {
            close_top(&stack_cancel, ctx, &editor_cancel)
        }));
    }
    push_submenu(
        ctx,
        stack,
        chrome,
        "Edit value",
        to_widget_ref(overlay),
        focus,
    );
}

/// Push a nested enable/disable toggle-list submenu. Closing commits the
/// aggregated `", "`-joined disabled set when it changed, matching the
/// window's `disabled_*` list semantics.
#[allow(clippy::too_many_arguments)]
fn open_toggles_submenu(
    ctx: &mut EventContext,
    stack: &Rc<RefCell<OverlayStack>>,
    editor: &WidgetRef,
    chrome: &OverlayChrome,
    parent: &Rc<RefCell<SettingList>>,
    activity: &Rc<RefCell<Vec<SelectorActivity>>>,
    target: ConfigTarget,
    owner: crate::interactive::SettingsOwner,
    title: &str,
    id: String,
    names: &[String],
    value: &str,
) {
    let disabled = split_names(value);
    let initial = names_join(&disabled);
    // Shared with the toggle rows' on_change so the close handler reads the
    // final set.
    let set = Rc::new(RefCell::new(disabled.clone()));
    let rows: Vec<SettingRow> = names
        .iter()
        .map(|name| SettingRow {
            id: name.clone(),
            label: name.clone(),
            value: if disabled.contains(name) {
                "disabled".to_string()
            } else {
                "enabled".to_string()
            },
            description: String::new(),
            kind: RowKind::Cycle(vec!["enabled".to_string(), "disabled".to_string()]),
            inherited: false,
            clear_to: String::new(),
        })
        .collect();
    let list = Rc::new(RefCell::new(SettingList::new(
        rows,
        chrome.select.clone(),
        false,
    )));
    let focus = list.borrow().focus_target();
    {
        let mut l = list.borrow_mut();
        let set_change = Rc::clone(&set);
        l.on_change = Some(Box::new(move |_ctx, name, value| {
            let mut set = set_change.borrow_mut();
            if value == "disabled" {
                set.insert(name.to_string());
            } else {
                set.remove(name);
            }
        }));
        let stack_close = Rc::clone(stack);
        let editor_close = Rc::clone(editor);
        let parent_close = Rc::clone(parent);
        let activity_close = Rc::clone(activity);
        let set_close = Rc::clone(&set);
        l.on_close = Some(Box::new(move |ctx| {
            let joined = names_join(&set_close.borrow());
            // A no-op close stays silent: committing an unchanged set would
            // fold a pointless notice.
            if joined != initial {
                parent_close.borrow().set_value(&id, &joined);
                activity_close
                    .borrow_mut()
                    .push(SelectorActivity::SettingChange {
                        owner: owner.clone(),
                        target,
                        id: id.clone(),
                        value: joined,
                    });
            }
            close_top(&stack_close, ctx, &editor_close);
        }));
    }
    push_submenu(ctx, stack, chrome, title, to_widget_ref(list), focus);
}

/// `", "`-joined display form of a disabled set (sorted, empty for "none").
fn names_join(set: &BTreeSet<String>) -> String {
    set.iter().cloned().collect::<Vec<_>>().join(", ")
}

/// Push a submenu overlay and move focus onto it. Submenus open from a
/// widget's capture handler, so the [`EventContext`] moves focus directly.
fn push_submenu(
    ctx: &mut EventContext,
    stack: &Rc<RefCell<OverlayStack>>,
    chrome: &OverlayChrome,
    title: &str,
    child: WidgetRef,
    focus: WidgetRef,
) {
    push_window(
        stack,
        chrome,
        title,
        subtitle_confirm_close(),
        child,
        Rc::clone(&focus),
        OverlayPlacement::Small,
    );
    ctx.request_focus(focus);
    ctx.redraw = true;
}

// ============================================================================
// Skills window
// ============================================================================

/// One discovered skill, as the window needs it.
pub(crate) struct SkillRow {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) path: String,
    pub(crate) enabled: bool,
    pub(crate) disable_model_invocation: bool,
}

/// A list opened on a loading placeholder, which its fill replaces with the
/// discovered rows once they land. The fill targets this captured list, never
/// the stack's `top()`.
pub(crate) type SkillsFill = Rc<RefCell<SettingList>>;

/// What the skills fill needs: the list to fill and the host it reads from.
pub(crate) struct SkillsFetch {
    pub(crate) list: SkillsFill,
    pub(crate) owner: crate::interactive::SettingsOwner,
}

/// Build one skills-window row per discovered skill. Each Enter toggles the
/// highlighted skill (see [`open_skills`]'s `on_change`), so every row is a
/// bool cycle.
pub(crate) fn build_skill_rows(skills: Vec<SkillRow>) -> Vec<SettingRow> {
    skills
        .into_iter()
        .map(|skill| {
            let mut description = String::new();
            if skill.disable_model_invocation {
                description.push_str("[model-invocation disabled] ");
            }
            description.push_str(&skill.description);
            description.push_str(&format!(" ({})", skill.path));
            SettingRow {
                id: skill.name.clone(),
                label: skill.name,
                value: if skill.enabled {
                    "enabled".to_string()
                } else {
                    "disabled".to_string()
                },
                description,
                kind: RowKind::Cycle(vec!["enabled".to_string(), "disabled".to_string()]),
                inherited: false,
                clear_to: String::new(),
            }
        })
        .collect()
}

/// A non-interactive placeholder row for the skills window (the loading
/// state, and the empty "no skills" state). The empty cycle set makes Enter
/// inert (see the [`SettingList`] Enter handler), so the placeholder never
/// toggles or fires a change, and its blank id keeps any stray toggle from
/// naming a real skill.
pub(crate) fn skills_placeholder_row(label: &str) -> SettingRow {
    SettingRow {
        id: String::new(),
        label: label.to_string(),
        value: String::new(),
        description: String::new(),
        kind: RowKind::Cycle(Vec::new()),
        inherited: false,
        clear_to: String::new(),
    }
}

/// Open the skills window with a loading placeholder and hand back the list
/// its fill replaces once discovery has answered.
///
/// The window opens immediately (on top of whatever is on the stack, e.g. the
/// palette) so the user sees it right away. The `on_change` (toggle) and
/// `on_close` wiring operates by row id/name, so it works unchanged once real
/// rows replace the placeholder. Does not move focus: the caller (host) posts
/// the refocus event.
pub(crate) fn open_skills(
    stack: &Rc<RefCell<OverlayStack>>,
    editor: &WidgetRef,
    chrome: &OverlayChrome,
    activity: &Rc<RefCell<Vec<SelectorActivity>>>,
    mut owner: crate::interactive::SettingsOwner,
) -> SkillsFetch {
    let list = Rc::new(RefCell::new(SettingList::new(
        vec![skills_placeholder_row("Loading skills\u{2026}")],
        chrome.select.clone(),
        false,
    )));
    owner.bind_rows(&list);
    let change_owner = owner.clone();
    let focus = list.borrow().focus_target();
    {
        let mut l = list.borrow_mut();
        let activity_change = Rc::clone(activity);
        l.on_change = Some(Box::new(move |_ctx, name, value| {
            activity_change
                .borrow_mut()
                .push(SelectorActivity::SkillToggle {
                    owner: change_owner.clone(),
                    name: name.to_string(),
                    disable: value == "disabled",
                });
        }));
        let stack_close = Rc::clone(stack);
        let editor_close = Rc::clone(editor);
        l.on_close = Some(Box::new(move |ctx| {
            close_top(&stack_close, ctx, &editor_close)
        }));
    }
    push_window(
        stack,
        chrome,
        "Skills",
        subtitle_edit_close("toggle"),
        to_widget_ref(Rc::clone(&list)),
        focus,
        OverlayPlacement::Large,
    );
    // The fill targets this captured list, never the stack's `top()`, so a
    // confirm of another opener from the still-open palette can't misdirect it.
    SkillsFetch { list, owner }
}

#[cfg(test)]
mod tests {
    use vaxis::cell::Color;

    use super::*;

    fn styles() -> SelectStyles {
        SelectStyles::default()
    }

    fn key(codepoint: u32, mods: Modifiers) -> Event {
        Event::KeyPress(Key {
            codepoint,
            mods,
            ..Key::default()
        })
    }

    fn enter() -> Event {
        key(Key::ENTER, Modifiers::empty())
    }

    fn send(list: &mut SettingList, event: &Event) {
        let mut ctx = EventContext::new();
        list.capture_event(&mut ctx, event);
    }

    fn cycle_row(id: &str, value: &str) -> SettingRow {
        SettingRow {
            id: id.to_string(),
            label: id.to_string(),
            value: value.to_string(),
            description: String::new(),
            kind: RowKind::Cycle(vec!["true".to_string(), "false".to_string()]),
            inherited: false,
            clear_to: String::new(),
        }
    }

    #[tokio::test]
    async fn settings_navigation_and_clicks_select_without_editing_and_keep_filter_focus() {
        for height in [9, 15] {
            let rows = (0..40)
                .map(|i| {
                    let mut row = cycle_row(&format!("row{i:02}"), "true");
                    row.description = "Details about the selected setting".into();
                    row
                })
                .collect();
            let list = Rc::new(RefCell::new(SettingList::new(rows, styles(), false)));
            let changes = Rc::new(RefCell::new(Vec::new()));
            let sink = Rc::clone(&changes);
            list.borrow_mut().on_change = Some(Box::new(move |_, id, value| {
                sink.borrow_mut().push((id.to_string(), value.to_string()));
            }));
            let focus = list.borrow().focus_target();
            let (mut app, root, _input) = crate::test_support::widget_app(
                to_widget_ref(Rc::clone(&list)),
                focus,
                Size { width: 50, height },
            )
            .await;
            let context = crate::test_support::draw_ctx(50, Some(height));
            let page = crate::test_support::rows(&list.borrow_mut().draw(&context))
                .iter()
                .filter(|line| line.starts_with("row"))
                .count();
            assert!(page > 1 && page < 40);
            app.handle_input(key(Key::PAGE_DOWN, Modifiers::empty()));
            app.render(&root).unwrap();
            assert_eq!(
                list.borrow().selected().unwrap().id,
                format!("row{page:02}")
            );
            let click = |row, col| {
                Event::Mouse(vaxis::mouse::Mouse {
                    row,
                    col,
                    xoffset: 0,
                    yoffset: 0,
                    mods: Default::default(),
                    button: vaxis::mouse::Button::Left,
                    kind: vaxis::mouse::Type::Press,
                })
            };
            app.handle_input(click(3, 30));
            assert_eq!(
                list.borrow().selected().unwrap().id,
                format!("row{:02}", page + 1)
            );
            assert!(
                changes.borrow().is_empty(),
                "clicks must not toggle a setting"
            );
            assert_eq!(list.borrow().selected().unwrap().value, "true");
            app.handle_input(enter());
            assert_eq!(
                &*changes.borrow(),
                &[(format!("row{:02}", page + 1), "false".into())]
            );
            for (code, id) in [(Key::END, "row39"), (Key::HOME, "row00")] {
                app.handle_input(key(code, Modifiers::empty()));
                app.render(&root).unwrap();
                assert_eq!(list.borrow().selected().unwrap().id, id);
            }
            for c in "row17".chars() {
                app.handle_input(Event::KeyPress(Key {
                    codepoint: u32::from(c),
                    text: Some(c.to_string().into()),
                    ..Key::default()
                }));
            }
            app.render(&root).unwrap();
            assert_eq!(
                list.borrow().selected().unwrap().id,
                "row17",
                "typing still filters after clicking"
            );
            app.handle_input(click(4, 4)); // Empty space below the sole result.
            app.handle_input(click(2, 49)); // Scrollbar column.
            assert_eq!(changes.borrow().len(), 1);
            app.handle_input(enter());
            assert_eq!(
                changes.borrow().last().unwrap(),
                &("row17".into(), "false".into())
            );
        }
    }

    #[test]
    fn trim_price_drops_trailing_zeros() {
        assert_eq!(trim_price(14.0), "14");
        assert_eq!(trim_price(2.5), "2.5");
        assert_eq!(trim_price(1.75), "1.75");
        assert_eq!(trim_price(0.1), "0.1");
        assert_eq!(trim_price(100.0), "100");
    }

    #[test]
    fn format_price_shows_rates_and_omits_when_free() {
        assert_eq!(format_price(1.75, 14.0).as_deref(), Some("$1.75/$14"));
        assert_eq!(format_price(5.0, 30.0).as_deref(), Some("$5/$30"));
        // A zero rate on one side still renders: the model isn't free.
        assert_eq!(format_price(1.0, 0.0).as_deref(), Some("$1/$0"));
        // Both zero means unknown or free, so the segment is dropped.
        assert_eq!(format_price(0.0, 0.0), None);
    }

    #[test]
    fn cycle_row_advances_value_and_fires_on_change() {
        let mut list = SettingList::new(vec![cycle_row("b", "true")], styles(), false);
        let sink: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let sink_c = Rc::clone(&sink);
        list.on_change = Some(Box::new(move |_ctx, id, value| {
            sink_c
                .borrow_mut()
                .push((id.to_string(), value.to_string()));
        }));

        send(&mut list, &enter());
        assert_eq!(
            sink.borrow().as_slice(),
            &[("b".to_string(), "false".to_string())]
        );
        // The row's displayed value advanced optimistically.
        assert_eq!(list.selected().map(|r| r.value), Some("false".to_string()));
    }

    #[test]
    fn submenu_row_fires_on_open_not_on_change() {
        let mut row = cycle_row("theme", "dark");
        row.kind = RowKind::Submenu;
        let mut list = SettingList::new(vec![row], styles(), false);
        let opened: Rc<RefCell<Option<(String, String)>>> = Rc::new(RefCell::new(None));
        let opened_c = Rc::clone(&opened);
        list.on_open = Some(Box::new(move |_ctx, id, value| {
            *opened_c.borrow_mut() = Some((id.to_string(), value.to_string()));
        }));
        list.on_change = Some(Box::new(|_ctx, _id, _v| {
            panic!("submenu row must not cycle")
        }));

        send(&mut list, &enter());
        assert_eq!(
            *opened.borrow(),
            Some(("theme".to_string(), "dark".to_string()))
        );
    }

    #[test]
    fn clear_chord_reverts_override_and_fires_on_clear() {
        let mut override_row = cycle_row("theme", "dark");
        override_row.inherited = false;
        override_row.clear_to = "light".to_string();
        let mut inherited_row = cycle_row("auto_compact", "true");
        inherited_row.inherited = true;
        let mut list = SettingList::new(vec![override_row, inherited_row], styles(), true);
        let sink: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let sink_c = Rc::clone(&sink);
        list.on_clear = Some(Box::new(move |_ctx, id, inherited| {
            sink_c
                .borrow_mut()
                .push((id.to_string(), inherited.to_string()));
        }));

        // Cursor on the override row: the clear reverts it to the inherited
        // value and hands the value to the host.
        send(&mut list, &key(u32::from('x'), Modifiers::CTRL));
        assert_eq!(
            sink.borrow().as_slice(),
            &[("theme".to_string(), "light".to_string())]
        );
        let selected = list.selected().expect("row");
        assert_eq!(selected.value, "light");
        // The row is now inherited, so a second clear is inert.
        send(&mut list, &key(u32::from('x'), Modifiers::CTRL));
        assert_eq!(
            sink.borrow().len(),
            1,
            "clearing an inherited row is a no-op"
        );
    }

    #[test]
    fn user_window_ignores_the_clear_chord() {
        let handles = crate::interactive::OverlayHandles::for_tests();
        let config = Config::default();
        open_settings(
            &handles.stack,
            &handles.editor,
            &handles.chrome,
            &handles.activity,
            &handles.settings_ui,
            ConfigTarget::User,
            SettingsValues::from_config(&config),
            SettingsValues::from_config(&config),
            BTreeSet::new(),
            SettingsCatalogs {
                owner: crate::interactive::SettingsOwner::new(
                    crate::control::Control::remote(
                        crate::remote::RemoteClient::new("http://127.0.0.1:1").unwrap(),
                    ),
                    "unconnected-widget-test".to_string(),
                    Arc::new(Vec::new()),
                ),
                models: Arc::new(Vec::new()),
                themes: Vec::new(),
                tools: Vec::new(),
                skills: Vec::new(),
            },
        );
        let ui = handles.settings_ui.borrow();
        let list = &ui.as_ref().expect("the user window opened").list;
        let before = list.borrow().selected().expect("selected setting").value;
        send(
            &mut list.borrow_mut(),
            &key(u32::from('x'), Modifiers::CTRL),
        );
        assert!(
            handles.activity.borrow().is_empty(),
            "the user window must not request a project clear"
        );
        assert_eq!(
            list.borrow().selected().expect("selected setting").value,
            before
        );
    }

    /// A `SelectStyles` whose `label` and `secondary` foregrounds differ, so a
    /// drawn row's dim-vs-regular styling can be read off its cell color.
    fn styles_label_vs_secondary(label: Color, secondary: Color) -> SelectStyles {
        SelectStyles {
            label: Style {
                fg: label,
                ..Style::default()
            },
            secondary: Style {
                fg: secondary,
                ..Style::default()
            },
            ..SelectStyles::default()
        }
    }

    /// Editing an inherited project row flips it from dim (inherited) to
    /// regular (overridden) styling on the very next draw, because the edit
    /// marks the row set on the current layer.
    ///
    /// Mutation guard: dropping the `set_inherited(false)` call in the cycle
    /// edit path leaves the row dim, so the post-edit assertion fails.
    #[test]
    fn editing_an_inherited_row_flips_to_overridden_styling() {
        use crate::test_support::{draw_ctx, flatten};

        let label = Color::Index(40);
        let secondary = Color::Index(244);
        let mut inherited = cycle_row("auto_compact", "true");
        inherited.inherited = true;
        let mut list = SettingList::new(
            vec![inherited],
            styles_label_vs_secondary(label, secondary),
            true,
        );
        let ctx = draw_ctx(60, Some(20));

        // The inherited row starts dim (the first list row is composited at
        // row 2, its label at col 0).
        let before = flatten(&list.draw(&ctx));
        assert_eq!(
            before[2][0].style.fg, secondary,
            "an inherited row reads dim before the edit"
        );

        // Editing it marks the row overridden, so the next draw reads regular.
        send(&mut list, &enter());
        let after = flatten(&list.draw(&ctx));
        assert_eq!(
            after[2][0].style.fg, label,
            "the edited row flips to the regular (override) style"
        );
    }

    /// The filter row is drawn behind the shared `> ` prompt marker, matching
    /// the other filter overlays. The marker sits on row 0 in the marker style.
    #[test]
    fn filter_row_carries_the_prompt_marker() {
        use crate::test_support::{draw_ctx, flatten};
        use vaxis::vxfw::FILTER_MARKER;

        let marker_fg = Color::Index(99);
        let sty = SelectStyles {
            marker: Style {
                fg: marker_fg,
                ..Style::default()
            },
            ..SelectStyles::default()
        };
        let mut list = SettingList::new(vec![cycle_row("auto_compact", "true")], sty, false);
        let grid = flatten(&list.draw(&draw_ctx(60, Some(20))));
        let marker: String = grid[0][..FILTER_MARKER.chars().count()]
            .iter()
            .map(|c| c.char.grapheme())
            .collect();
        assert_eq!(marker, FILTER_MARKER);
        assert_eq!(
            grid[0][0].style.fg, marker_fg,
            "the marker carries the marker style"
        );

        // A runtime restyle re-tints the marker on the next draw.
        let swapped = Color::Index(41);
        list.set_styles(SelectStyles {
            marker: Style {
                fg: swapped,
                ..Style::default()
            },
            ..SelectStyles::default()
        });
        let after = flatten(&list.draw(&draw_ctx(60, Some(20))));
        assert_eq!(
            after[0][0].style.fg, swapped,
            "set_styles re-tints the marker on the next draw"
        );
    }

    /// Project mode no longer prepends an override glyph, and a project row and
    /// a global row start their label at the same column.
    #[test]
    fn project_and_global_rows_share_indentation_without_a_glyph() {
        use crate::test_support::{draw_ctx, rows};

        // Cover both override and inherited rows: a glyph or an
        // inherited-only indent shift would move one of them off col 0.
        let mut override_row = cycle_row("auto_compact", "true");
        override_row.inherited = false;
        let mut inherited_row = cycle_row("bash_rtk", "true");
        inherited_row.inherited = true;
        let mut project = SettingList::new(vec![override_row, inherited_row], styles(), true);
        let mut global = SettingList::new(vec![cycle_row("auto_compact", "true")], styles(), false);
        let ctx = draw_ctx(60, Some(20));

        let project_text = rows(&project.draw(&ctx));
        let global_text = rows(&global.draw(&ctx));

        assert!(
            project_text.iter().all(|l| !l.contains('\u{25cf}')),
            "no override glyph is drawn in project mode: {project_text:?}"
        );
        let col = |text: &[String], label: &str| text.iter().find_map(|l| l.find(label));
        let project_override_col =
            col(&project_text, "auto_compact").expect("override row present");
        let project_inherited_col = col(&project_text, "bash_rtk").expect("inherited row present");
        let global_col = col(&global_text, "auto_compact").expect("global row present");
        assert_eq!(
            project_override_col, 0,
            "the override label starts at col 0 in project mode"
        );
        assert_eq!(
            project_inherited_col, 0,
            "the inherited label starts at col 0 in project mode"
        );
        assert_eq!(
            project_override_col, global_col,
            "both windows lay the label out at the same column"
        );
    }

    /// The project window renders the override legend as the bottommost body
    /// row, indented at col 2 in the muted secondary style. The global window
    /// has no override concept, so it never shows the legend.
    #[test]
    fn project_window_renders_the_override_legend_global_does_not() {
        use crate::test_support::{draw_ctx, flatten, rows};

        let secondary = Color::Index(244);
        let sty = SelectStyles {
            secondary: Style {
                fg: secondary,
                ..Style::default()
            },
            ..SelectStyles::default()
        };
        // Wide enough for the legend to fit on one line, tall enough to keep
        // the panel/legend budget above `MIN_LIST_ROWS`.
        let ctx = draw_ctx(90, Some(20));

        let mut project =
            SettingList::new(vec![cycle_row("auto_compact", "true")], sty.clone(), true);
        let project_surface = project.draw(&ctx);
        let project_text = rows(&project_surface);
        let last = project_text
            .iter()
            .rposition(|l| !l.is_empty())
            .expect("project body has content");
        assert_eq!(
            project_text[last].find(SETTINGS_OVERRIDE_LEGEND),
            Some(2),
            "the legend is the bottom body row, indented at col 2: {project_text:?}"
        );
        assert_eq!(
            flatten(&project_surface)[last][2].style.fg,
            secondary,
            "the legend reads in the muted secondary style"
        );

        let mut global = SettingList::new(vec![cycle_row("auto_compact", "true")], sty, false);
        let global_text = rows(&global.draw(&ctx));
        assert!(
            global_text
                .iter()
                .all(|l| !l.contains(SETTINGS_OVERRIDE_LEGEND)),
            "the global window never shows the legend: {global_text:?}"
        );
    }

    #[test]
    fn escape_fires_on_close() {
        let mut list = SettingList::new(vec![cycle_row("b", "true")], styles(), false);
        let closed = Rc::new(RefCell::new(false));
        let closed_c = Rc::clone(&closed);
        list.on_close = Some(Box::new(move |_ctx| *closed_c.borrow_mut() = true));
        send(&mut list, &key(Key::ESCAPE, Modifiers::empty()));
        assert!(*closed.borrow());
    }

    /// `set_rows` swaps the whole row set (the skills window's async fill) and
    /// re-applies the filter: the old rows are gone, the new rows show, the
    /// cursor resets to the first re-derived row, and the refreshed item count
    /// makes every new row reachable. Navigating to the second row is the part
    /// that fails on a stale filter: without the re-derivation the item count
    /// still reflects the single pre-swap row and clamps the cursor to the top.
    #[test]
    fn set_rows_replaces_rows_and_reapplies_the_filter() {
        let mut list = SettingList::new(vec![cycle_row("old", "true")], styles(), false);
        list.set_rows(vec![cycle_row("a", "true"), cycle_row("b", "false")]);
        assert_eq!(list.value_of("old"), None, "old row gone");
        assert_eq!(list.value_of("a").as_deref(), Some("true"));
        assert_eq!(list.value_of("b").as_deref(), Some("false"));
        assert_eq!(
            list.selected().map(|r| r.id),
            Some("a".to_string()),
            "cursor reset to the first re-derived row"
        );
        send(&mut list, &key(Key::DOWN, Modifiers::empty()));
        assert_eq!(
            list.selected().map(|r| r.id),
            Some("b".to_string()),
            "the second re-derived row is reachable via the refreshed item count"
        );
    }

    #[test]
    fn live_row_replacement_keeps_the_selected_action_and_removes_missing_rows() {
        let mut list = SettingList::new(
            vec![cycle_row("a", "true"), cycle_row("b", "true")],
            styles(),
            false,
        );
        let actions = Rc::new(RefCell::new(Vec::new()));
        let observed = Rc::clone(&actions);
        list.on_change = Some(Box::new(move |_, id, value| {
            observed
                .borrow_mut()
                .push((id.to_string(), value.to_string()))
        }));
        send(&mut list, &key(Key::DOWN, Modifiers::empty()));
        list.replace_rows(vec![
            cycle_row("c", "true"),
            cycle_row("d", "true"),
            cycle_row("b", "false"),
        ]);
        send(&mut list, &enter());
        assert_eq!(*actions.borrow(), vec![("b".into(), "true".into())]);
        assert!(list.value_of("a").is_none());
        list.replace_rows(vec![
            cycle_row("c", "true"),
            cycle_row("d", "true"),
            cycle_row("e", "true"),
        ]);
        send(&mut list, &enter());
        assert_eq!(actions.borrow().last(), Some(&("c".into(), "false".into())));
    }

    #[test]
    fn live_row_replacement_preserves_mouse_scrolling_away_from_selection() {
        use crate::test_support::{draw_ctx, rows};
        let data = |value| {
            (0..20)
                .map(|i| cycle_row(&format!("row-{i:02}"), value))
                .collect()
        };
        let visible = |surface: &Surface| {
            rows(surface)
                .iter()
                .filter_map(|line| {
                    line.split_whitespace()
                        .find(|text| text.starts_with("row-"))
                        .map(str::to_string)
                })
                .collect::<Vec<_>>()
        };
        let mut list = SettingList::new(data("true"), styles(), false);
        let ctx = draw_ctx(60, Some(9));
        list.draw(&ctx);
        let wheel = Event::Mouse(vaxis::mouse::Mouse {
            col: 0,
            row: 0,
            xoffset: 0,
            yoffset: 0,
            button: vaxis::mouse::Button::WheelDown,
            mods: vaxis::mouse::Modifiers::empty(),
            kind: vaxis::mouse::Type::Press,
        });
        for _ in 0..3 {
            list.list
                .borrow_mut()
                .handle_event(&mut EventContext::new(), &wheel);
        }
        let scrolled = visible(&list.draw(&ctx));
        assert!(!scrolled.is_empty() && !scrolled.iter().any(|row| row == "row-00"));
        assert_eq!(
            list.selected().unwrap().id,
            "row-00",
            "wheel scrolling must leave selection outside the viewport"
        );
        for value in ["true", "false"] {
            list.replace_rows(data(value));
            assert_eq!(
                visible(&list.draw(&ctx)),
                scrolled,
                "live values must not pull the viewport back to selection"
            );
        }
    }

    /// The skills placeholder row is inert on Enter: its empty cycle set fires
    /// no change and does not panic.
    #[test]
    fn skills_placeholder_row_is_inert_on_enter() {
        let mut list = SettingList::new(
            vec![skills_placeholder_row("Loading skills\u{2026}")],
            styles(),
            false,
        );
        list.on_change = Some(Box::new(|_ctx, _id, _v| {
            panic!("placeholder row must not fire a change")
        }));
        send(&mut list, &enter());
    }

    /// Every schema option surfaces as a row, with the `model_api` /
    /// `model_name` pair folded into the model row, mirroring `aj`'s drift
    /// guard.
    #[test]
    fn build_setting_rows_covers_every_schema_option() {
        let values = SettingsValues::from_config(&Config::default());
        let inherited = SettingsValues::from_config(&Config::default());
        let rows = build_setting_rows(&values, &inherited, false, &BTreeSet::new());
        for option in Config::OPTIONS {
            // `model_name` folds into the model row (`model_api`).
            if matches!(option.name, "model_name" | "oracle_model_name") {
                continue;
            }
            let id = row_id_for(option.name);
            assert!(
                rows.iter().any(|r| r.id == id),
                "config option {} has no settings-window row",
                option.name
            );
        }
        // The model pair folds to exactly one row.
        assert_eq!(rows.iter().filter(|r| r.id == MODEL_SETTING_ID).count(), 1);
        assert!(!rows.iter().any(|r| r.id == "model_name"));
    }

    #[test]
    fn oracle_settings_show_their_own_defaults_and_standard_controls() {
        use crate::test_support::{draw_ctx, rows};
        let defaults = SettingsValues::from_config(&Config::default());
        assert_eq!(defaults.values["model_name"], "claude-opus-5");
        assert_eq!(defaults.values["oracle_model_name"], "claude-fable-5-2");
        let model_rows = build_setting_rows(&defaults, &defaults, false, &BTreeSet::new())
            .into_iter()
            .filter(|row| row.id == MODEL_SETTING_ID || row.id == "oracle_model")
            .collect();
        let mut list = SettingList::new(model_rows, styles(), false);
        let page = rows(&list.draw(&draw_ctx(100, Some(18)))).join("\n");
        assert!(page.contains("anthropic/claude-opus-5"), "{page}");
        assert!(page.contains("anthropic/claude-fable-5-2"), "{page}");
        let configured = SettingsValues::from_config(&Config {
            model_api: Some("openai".into()),
            model_name: Some("different-main".into()),
            thinking: Some(aj_conf::ConfigThinkingLevel::Off),
            ..Config::default()
        });
        let settings = build_setting_rows(
            &configured,
            &defaults,
            true,
            &BTreeSet::from(["model_name".into(), "model_api".into()]),
        );
        assert_eq!(
            settings
                .iter()
                .find(|row| row.id == MODEL_SETTING_ID)
                .unwrap()
                .clear_to,
            "anthropic/claude-opus-5"
        );
        assert_eq!(
            settings
                .iter()
                .find(|row| row.id == "oracle_model")
                .unwrap()
                .clear_to,
            "anthropic/claude-fable-5-2"
        );
        let oracle: Vec<_> = settings
            .into_iter()
            .filter(|row| row.id.starts_with("oracle_"))
            .collect();
        assert_eq!(oracle.len(), 4);
        assert!(oracle.iter().all(|row| row.id != "oracle_speed"));
        assert!(matches!(
            oracle
                .iter()
                .find(|row| row.id == "oracle_thinking")
                .unwrap()
                .kind,
            RowKind::Submenu
        ));
        let mut list = SettingList::new(oracle, styles(), false);
        let page = rows(&list.draw(&draw_ctx(100, Some(18)))).join("\n");
        assert!(page.contains("oracle_model"));
        assert!(page.contains("anthropic/claude-fable-5-2"), "{page}");
        assert!(!page.contains("Follow main"));
        assert!(!page.contains("inherits the main"));
    }

    #[test]
    fn settings_show_the_hosts_values_without_resolving_them() {
        use crate::test_support::{draw_ctx, rows};
        let config = Config {
            model_api: Some("custom-provider".into()),
            model_name: Some("custom-main".into()),
            oracle_model_api: Some("another-provider".into()),
            oracle_model_name: Some("custom-oracle".into()),
            ..Config::default()
        };
        let values = SettingsValues::from_config(&config);
        let model_rows: Vec<_> = build_setting_rows(&values, &values, false, &BTreeSet::new())
            .into_iter()
            .filter(|row| row.id == MODEL_SETTING_ID || row.id == "oracle_model")
            .collect();
        assert!(
            model_rows
                .iter()
                .all(|row| matches!(row.kind, RowKind::Submenu))
        );
        let mut list = SettingList::new(model_rows, styles(), false);
        let page = rows(&list.draw(&draw_ctx(100, Some(18)))).join("\n");
        assert!(page.contains("custom-provider/custom-main"), "{page}");
        assert!(page.contains("another-provider/custom-oracle"), "{page}");

        let presentation = SettingsValues::from_values(std::collections::BTreeMap::from([(
            "show_frame_stats".into(),
            "false".into(),
        )]));
        let client_rows = build_setting_rows(&presentation, &presentation, false, &BTreeSet::new());
        assert_eq!(client_rows.len(), 1);
        assert_eq!(client_rows[0].id, "show_frame_stats");
    }

    /// `from_config` seeds `show_frame_stats` and it surfaces as a bool cycle
    /// row carrying the configured value.
    #[test]
    fn show_frame_stats_seeds_and_surfaces_as_a_bool_cycle_row() {
        let mut config = Config::default();
        config.show_frame_stats = true;
        let values = SettingsValues::from_config(&config);
        assert_eq!(
            values.values["show_frame_stats"], "true",
            "from_config seeds the flag"
        );

        let inherited = SettingsValues::from_config(&Config::default());
        let rows = build_setting_rows(&values, &inherited, false, &BTreeSet::new());
        let row = rows
            .iter()
            .find(|r| r.id == "show_frame_stats")
            .expect("show_frame_stats row is present");
        assert_eq!(row.value, "true");
        match &row.kind {
            RowKind::Cycle(vals) => assert_eq!(vals, &["true".to_string(), "false".to_string()]),
            RowKind::Submenu => panic!("show_frame_stats must be a bool cycle row"),
        }
    }

    /// The width row carries the configured columns, and it opens a submenu
    /// rather than cycling: there is nothing to cycle through.
    #[test]
    fn sidebar_cols_surfaces_as_a_row_carrying_its_columns() {
        let config = Config {
            sidebar_cols: 40,
            ..Config::default()
        };
        let values = SettingsValues::from_config(&config);
        let inherited = SettingsValues::from_config(&Config::default());
        let rows = build_setting_rows(&values, &inherited, false, &BTreeSet::new());
        let row = rows
            .iter()
            .find(|r| r.id == "sidebar_cols")
            .expect("sidebar_cols row is present");
        assert_eq!(row.value, "40", "the row shows a width nobody configured");
        assert_eq!(
            row.clear_to,
            aj_conf::DEFAULT_SIDEBAR_COLS.to_string(),
            "clearing a project override has to name the width it reverts to",
        );
        match &row.kind {
            RowKind::Submenu => {}
            RowKind::Cycle(vals) => panic!("a width is entered, not cycled: {vals:?}"),
        }
    }

    #[test]
    fn next_cycle_value_wraps_and_falls_back() {
        let values = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(next_cycle_value(&values, "a"), "b");
        assert_eq!(next_cycle_value(&values, "c"), "a");
        // An unknown current lands on the first value.
        assert_eq!(next_cycle_value(&values, "z"), "a");
    }

    #[test]
    fn speed_picker_uses_catalog_identity_labels_and_prices() {
        use aj_models::registry::{ModelCost, SpeedMode};
        use aj_models::types::Speed;
        let model = ModelInfo {
            speed_modes: vec![SpeedMode {
                speed: Speed::Named("priority-2".into()),
                name: "Priority capacity".into(),
                description: "Lower latency".into(),
                wire_value: "priority".into(),
                cost: Some(ModelCost {
                    input: 2.5,
                    output: 14.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                    tiers: Vec::new(),
                }),
            }],
            ..aj_app::test_support::scripted_model_info()
        };
        let items = speed_items("priority-2", Some(&model));
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].filter_key, UNSET_VALUE);
        assert_eq!(items[1].filter_key, "standard");
        assert_eq!(items[2].filter_key, "priority-2");
        let mut picker = FilterableSelect::new(items, styles());
        let page =
            crate::test_support::rows(&picker.draw(&crate::test_support::draw_ctx(100, Some(10))))
                .join("\n");
        assert!(page.contains("Priority capacity (current)"), "{page}");
        assert!(page.contains("Lower latency · $2.5/$14"), "{page}");
        assert_eq!(speed_items("default", None).len(), 2);
        let values = SettingsValues::from_config(&Config::default());
        let rows = build_setting_rows(&values, &values, false, &BTreeSet::new());
        assert!(!rows.iter().any(|row| row.id == "oracle_speed"));
        let row = rows.iter().find(|row| row.id == "speed").unwrap();
        assert_eq!(row.value, UNSET_VALUE);
        assert!(matches!(row.kind, RowKind::Submenu));
    }

    #[test]
    fn speed_selector_preserves_unsupported_preference_and_confirms_sub_target() {
        let handles = crate::interactive::OverlayHandles::for_tests();
        let select = open_selector_loading(
            &handles.stack,
            &handles.editor,
            &handles.chrome,
            "Sub-thread speed",
        );
        select
            .borrow_mut()
            .capture_event(&mut EventContext::new(), &enter());
        assert!(handles.activity.borrow().is_empty(), "loading is inert");
        let owner = crate::interactive::SettingsOwner::new(
            crate::control::Control::remote(
                crate::remote::RemoteClient::new("http://127.0.0.1:1").unwrap(),
            ),
            "speed-widget-test".into(),
            Arc::new(Vec::new()),
        );
        fill_speed(
            &handles,
            &select,
            owner,
            &[],
            AgentId::Sub(7),
            None,
            Some("priority-2"),
        );
        assert!(
            select
                .borrow()
                .visible_labels()
                .contains(&"priority-2 (current, not offered by this model)".to_string())
        );
        select
            .borrow_mut()
            .capture_event(&mut EventContext::new(), &enter());
        assert!(matches!(handles.activity.borrow().as_slice(),
            [SelectorActivity::SpeedConfirmed { target: AgentId::Sub(7), speed: Some(aj_models::types::Speed::Named(name)), .. }]
            if name == "priority-2"
        ));
        assert!(!handles.stack.borrow().is_open());
    }

    #[test]
    fn thinking_selector_with_uncatalogued_model_still_confirms_edits() {
        let handles = crate::interactive::OverlayHandles::for_tests();
        let select = open_selector_loading(
            &handles.stack,
            &handles.editor,
            &handles.chrome,
            "Thinking effort",
        );
        select
            .borrow_mut()
            .capture_event(&mut EventContext::new(), &enter());
        assert!(handles.activity.borrow().is_empty(), "loading is inert");
        let catalog = Arc::new(vec![ModelInfo {
            provider: "fixture".into(),
            id: "advertised".into(),
            reasoning: false,
            reasoning_options: Vec::new(),
            ..aj_app::test_support::scripted_model_info()
        }]);
        assert!(
            thinking_levels_for(&catalog[0])
                .iter()
                .all(|level| level.name != "high")
        );
        let model = ("fixture".into(), "injected".into());
        let owner = crate::interactive::SettingsOwner::new(
            crate::control::Control::remote(
                crate::remote::RemoteClient::new("http://127.0.0.1:1").unwrap(),
            ),
            "selector-widget-test".into(),
            Arc::clone(&catalog),
        );
        fill_thinking(
            &handles,
            &select,
            owner,
            &catalog,
            AgentId::Main,
            Some(&model),
            Some("low"),
        );
        assert!(
            select
                .borrow()
                .visible_labels()
                .contains(&"low (current)".to_string())
        );
        assert!(
            select
                .borrow()
                .visible_labels()
                .contains(&"high".to_string())
        );
        select
            .borrow()
            .select_matching(|item| item.filter_key == "high");
        select
            .borrow_mut()
            .capture_event(&mut EventContext::new(), &enter());
        assert!(matches!(
            handles.activity.borrow().as_slice(),
            [SelectorActivity::ThinkingConfirmed {
                target: AgentId::Main,
                level: Some(ThinkingConfig::High),
                ..
            }]
        ));
        assert!(!handles.stack.borrow().is_open());
    }

    #[test]
    fn thinking_items_tag_the_current_level() {
        let all: Vec<&ThinkingOption> = THINKING_LEVELS.iter().collect();
        let items = thinking_items("high", &all);
        assert!(items.iter().any(|i| i.label == "high (current)"));
        assert!(items.iter().all(|i| i.filter_key != "high (current)"));
    }

    fn desc_row(id: &str, value: &str, description: &str) -> SettingRow {
        SettingRow {
            id: id.to_string(),
            label: id.to_string(),
            value: value.to_string(),
            description: description.to_string(),
            kind: RowKind::Cycle(vec!["true".to_string(), "false".to_string()]),
            inherited: false,
            clear_to: String::new(),
        }
    }

    /// The cursored row's description renders in a panel below the list,
    /// indented 2, and no description text appears inline on the `label  value`
    /// rows.
    #[test]
    fn description_renders_below_the_list_not_inline() {
        use crate::test_support::{draw_ctx, rows};

        let mut list = SettingList::new(
            vec![
                desc_row("alpha", "true", "First option description."),
                desc_row("bravo", "false", "Second option description."),
            ],
            styles(),
            false,
        );
        let ctx = draw_ctx(60, Some(20));
        let text = rows(&list.draw(&ctx));

        // The list rows carry only `label  value`: no inline description.
        assert!(
            text.iter().any(|l| l == "alpha  true"),
            "first row is label+value only: {text:?}"
        );
        assert!(
            text.iter().any(|l| l == "bravo  false"),
            "second row is label+value only: {text:?}"
        );
        // The cursored row's description sits below the list, indented 2. The
        // position check guards against drawing the panel above the list.
        let last_list_row = text
            .iter()
            .rposition(|l| l == "alpha  true" || l == "bravo  false")
            .expect("list rows present");
        let desc_row = text
            .iter()
            .position(|l| l == "  First option description.")
            .expect("cursored description rendered, indented 2");
        assert!(
            desc_row > last_list_row,
            "description panel sits below the list rows (desc {desc_row}, last row {last_list_row}): {text:?}"
        );
        // Only the cursored row's description shows.
        assert!(
            !text
                .iter()
                .any(|l| l.contains("Second option description.")),
            "the non-cursored row's description is not shown: {text:?}"
        );
    }

    /// Moving the cursor down swaps the panel to the newly cursored row's
    /// description.
    #[test]
    fn description_panel_tracks_the_cursor() {
        use crate::test_support::{draw_ctx, rows};

        let mut list = SettingList::new(
            vec![
                desc_row("alpha", "true", "First option description."),
                desc_row("bravo", "false", "Second option description."),
            ],
            styles(),
            false,
        );
        let ctx = draw_ctx(60, Some(20));

        send(&mut list, &key(Key::DOWN, Modifiers::empty()));
        let text = rows(&list.draw(&ctx));
        assert!(
            text.iter().any(|l| l == "  Second option description."),
            "the panel follows the cursor to the second row: {text:?}"
        );
        assert!(
            !text.iter().any(|l| l.contains("First option description.")),
            "the first row's description is no longer shown: {text:?}"
        );
    }

    /// Enough no-description rows to overflow a short list slot. Without a
    /// description the below-list panel is dropped, so the slot spans the whole
    /// overlay height minus the filter row and its separator.
    fn plain_rows(n: usize) -> Vec<SettingRow> {
        (0..n)
            .map(|i| cycle_row(&format!("row{i}"), "true"))
            .collect()
    }

    /// The composited rows carrying the vertical thumb glyph on the list slot's
    /// right edge.
    fn thumb_rows(surface: &Surface, width: u16) -> Vec<usize> {
        let last_col = usize::from(width - 1);
        crate::test_support::flatten(surface)
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.get(last_col)
                    .is_some_and(|c| c.char.grapheme() == "\u{2590}")
            })
            .map(|(r, _)| r)
            .collect()
    }

    /// A list that overflows its slot draws the vertical thumb on the right
    /// edge, in the list slot below the filter row.
    #[test]
    fn scrollbar_thumb_appears_when_the_list_overflows() {
        use crate::test_support::draw_ctx;

        let mut list = SettingList::new(plain_rows(12), styles(), false);
        let ctx = draw_ctx(30, Some(6));
        let rows = thumb_rows(&list.draw(&ctx), 30);
        assert!(!rows.is_empty(), "a thumb is drawn for an overflowing list");
        assert!(
            rows.iter().all(|&r| r >= 2),
            "the thumb stays in the list slot below the filter row: {rows:?}"
        );
    }

    /// Scrolling the cursor to the bottom moves the thumb down: its top row
    /// sits lower than when the list is pinned at the top.
    #[test]
    fn scrollbar_thumb_tracks_scrolling() {
        use crate::test_support::draw_ctx;

        let mut list = SettingList::new(plain_rows(12), styles(), false);
        let ctx = draw_ctx(30, Some(6));
        let top = *thumb_rows(&list.draw(&ctx), 30)
            .first()
            .expect("thumb drawn at the top");
        // Drive the cursor to the bottom, redrawing so each move reconciles the
        // scroll position the thumb reads on the next draw.
        for _ in 0..12 {
            send(&mut list, &key(Key::DOWN, Modifiers::empty()));
            let _ = list.draw(&ctx);
        }
        let bottom = *thumb_rows(&list.draw(&ctx), 30)
            .first()
            .expect("thumb still drawn at the bottom");
        assert!(
            bottom > top,
            "the thumb moved down as the list scrolled (top {top}, bottom {bottom})"
        );
    }

    /// A list that fits its slot draws no thumb, matching the content overlays.
    #[test]
    fn scrollbar_thumb_absent_when_the_list_fits() {
        use crate::test_support::draw_ctx;

        let mut list = SettingList::new(plain_rows(3), styles(), false);
        let ctx = draw_ctx(30, Some(12));
        assert!(
            thumb_rows(&list.draw(&ctx), 30).is_empty(),
            "no thumb is drawn when the list fits the slot"
        );
    }

    /// A `SelectStyles` whose only non-default field is the thumb foreground,
    /// so a tinted thumb cell can't be confused with any other column's color.
    fn styles_with_thumb(thumb: Color) -> SelectStyles {
        SelectStyles {
            scrollbar_thumb: Style {
                fg: thumb,
                ..Style::default()
            },
            ..SelectStyles::default()
        }
    }

    /// The foreground of the first vertical thumb cell on the list slot's right
    /// edge. Composites the surface tree (the thumb lives in the list slot's
    /// child) and reads the cell's style, mirroring the `thumb_rows` capture.
    fn thumb_fg(surface: &Surface, width: u16) -> Color {
        let last_col = usize::from(width - 1);
        let row = *thumb_rows(surface, width)
            .first()
            .expect("a thumb cell is drawn");
        crate::test_support::flatten(surface)[row][last_col]
            .style
            .fg
    }

    /// The drawn thumb glyph carries the configured `scrollbar_thumb`
    /// foreground, and a theme swap via `set_styles` re-tints it on the next
    /// draw. This pins the `apply_thumb_style` call: dropping the tint (a
    /// `Style::default()` no-op) fails here rather than passing on the shared
    /// default glyph, which already matches on its grapheme alone.
    #[test]
    fn scrollbar_thumb_carries_the_configured_tint() {
        use crate::test_support::draw_ctx;

        let first = Color::Index(200);
        let mut list = SettingList::new(plain_rows(12), styles_with_thumb(first), false);
        let ctx = draw_ctx(30, Some(6));
        assert_eq!(
            thumb_fg(&list.draw(&ctx), 30),
            first,
            "the thumb is tinted with the configured scrollbar_thumb color"
        );

        // A theme reload swaps the styles; the next draw re-tints the thumb
        // without rebuilding the bars.
        let second = Color::Index(51);
        list.set_styles(styles_with_thumb(second));
        assert_eq!(
            thumb_fg(&list.draw(&ctx), 30),
            second,
            "set_styles re-tints the thumb on the next draw"
        );
    }
}
