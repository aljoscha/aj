//! Command catalog for the command palette and help overlay.
//!
//! [`COMMANDS`] enumerates every command the palette and the help
//! overlay surface, each carrying the [`CommandAction`] the host
//! performs when the command is chosen. The catalog is consumed by
//! the command-palette overlay (which groups by category and
//! supports fuzzy search) and by the help overlay (which lists every
//! entry). The interactive UI dispatches the chosen [`CommandAction`].
//!
//! Because each entry carries its own action, adding a command is a
//! single edit here: append a [`Command`] with the appropriate
//! [`CommandAction`]. There is no separate parser to keep in sync.

use std::sync::Arc;

use aj_models::ThinkingConfig;
use aj_models::registry::{ModelInfo, ModelRegistry};

/// One entry in the static catalog. A static `&str` keeps the list
/// declarable as a `const` and avoids per-startup allocation.
///
/// Field contracts:
/// - `name`: stable command token. The catalog key, the palette's
///   stable item id, and the fuzzy-search anchor.
/// - `title`: friendly label shown as the primary column in the
///   command palette and help overlay. Decoupled from `name` so the
///   UI can read cleanly (e.g. category `agent` + title `oracle model`)
///   without the token having to carry the whole phrase.
/// - `category`: short label grouping commands in the palette UI.
///   Also part of the palette's fuzzy-search key, so typing a
///   category surfaces the whole group.
/// - `description`: one-line human-readable summary.
/// - `action_id`: optional action ID in the keybindings manager
///   whose bound key globally invokes this command. When set, the
///   palette and help UI resolve the current binding at render
///   time and display it in the shortcut column, so rebinding the
///   action in `~/.aj/config.toml` automatically updates the
///   visible label. `None` means the command has no global
///   keyboard trigger.
/// - `action`: what the host does when this command is chosen.
pub struct Command {
    pub name: &'static str,
    pub title: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub action_id: Option<&'static str>,
    pub action: CommandAction,
}

/// Every command the palette and help overlay surface.
///
/// All commands are zero-argument: choosing one either opens a
/// selector overlay or performs an inline action. The palette and
/// help UI are the discovery surface.
pub const COMMANDS: &[Command] = &[
    Command {
        name: "goal",
        title: "goal",
        category: "session",
        description: "Manage this session's goal: objective, token budget, status, pause, resume, and clear.",
        action_id: None,
        action: CommandAction::Goal,
    },
    Command {
        name: "thinking",
        title: "thinking effort",
        category: "agent",
        description: "Set the focused agent's reasoning effort for this session.",
        action_id: None,
        action: CommandAction::OpenThinkingSelector,
    },
    Command {
        name: "speed",
        title: "speed",
        category: "agent",
        description: "Set shared Main and Oracle speed for this session, or override the focused sub-thread.",
        action_id: None,
        action: CommandAction::OpenSpeedSelector,
    },
    Command {
        name: "model",
        title: "model",
        category: "agent",
        description: "Use a different model for the focused agent in this session.",
        action_id: None,
        action: CommandAction::OpenModelSelector,
    },
    Command {
        name: "oracle-model",
        title: "oracle model",
        category: "agent",
        description: "Set this session's Oracle model, starting with the next Main turn.",
        action_id: None,
        action: CommandAction::OpenOracleModelSelector,
    },
    Command {
        name: "oracle-thinking",
        title: "oracle thinking effort",
        category: "agent",
        description: "Set this session's Oracle reasoning effort, starting with the next Main turn.",
        action_id: None,
        action: CommandAction::OpenOracleThinkingSelector,
    },
    Command {
        name: "login",
        title: "login",
        category: "auth",
        description: "Add or replace a provider OAuth account.",
        action_id: None,
        action: CommandAction::OpenLoginSelector,
    },
    Command {
        name: "logout",
        title: "logout",
        category: "auth",
        description: "Remove a stored account or credential.",
        action_id: None,
        action: CommandAction::OpenLogoutSelector,
    },
    Command {
        name: "account",
        title: "account",
        category: "auth",
        description: "Choose an account for this session.",
        action_id: None,
        action: CommandAction::OpenAccountSelector,
    },
    Command {
        name: "auth-default",
        title: "default account",
        category: "auth",
        description: "Choose the account used by sessions set to Provider default.",
        action_id: None,
        action: CommandAction::OpenDefaultAccountSelector,
    },
    Command {
        name: "auth",
        title: "status",
        category: "auth",
        description: "Show authentication status for each provider and account.",
        action_id: None,
        action: CommandAction::OpenAuthStatus,
    },
    Command {
        name: "usage",
        title: "usage",
        category: "auth",
        description: "Show plan usage and rate-limit status for each provider.",
        action_id: None,
        action: CommandAction::OpenUsageStatus,
    },
    Command {
        name: "resume",
        title: "resume",
        category: "session",
        description: "Resume a different session.",
        action_id: None,
        action: CommandAction::OpenSessionSelector,
    },
    Command {
        name: "tree",
        title: "tree",
        category: "session",
        description: "Navigate this session's branches and switch between them.",
        action_id: None,
        action: CommandAction::OpenSessionTree,
    },
    Command {
        name: "new",
        title: "new",
        category: "session",
        description: "Start a fresh session (kept on disk).",
        action_id: Some(crate::keybindings::ACTION_SESSION_NEW),
        action: CommandAction::NewSession,
    },
    Command {
        name: "info",
        title: "info",
        category: "session",
        description: "Show details and statistics for the current session.",
        action_id: None,
        action: CommandAction::OpenSessionInfo,
    },
    Command {
        name: "tag",
        title: "tag",
        category: "session",
        description: "Name this session; the name shows in place of its id. Empty clears it.",
        action_id: Some(crate::keybindings::ACTION_SESSION_TAG),
        action: CommandAction::OpenSessionTag,
    },
    Command {
        name: "env",
        title: "environment",
        category: "session",
        description: "Add, edit, or remove environment variables on this branch.",
        action_id: None,
        action: CommandAction::OpenSessionEnv,
    },
    Command {
        name: "archive",
        title: "archive",
        category: "session",
        description: "Put this session away, or bring it back. It keeps working either way.",
        action_id: Some(crate::keybindings::ACTION_SESSION_ARCHIVE),
        action: CommandAction::ArchiveSession,
    },
    Command {
        name: "export",
        title: "export",
        category: "session",
        description: "Export this session to a shareable HTML file.",
        action_id: None,
        action: CommandAction::ExportHtml,
    },
    Command {
        name: "continue",
        title: "continue",
        category: "session",
        description: "Resume a turn that was interrupted, without a new message.",
        action_id: None,
        action: CommandAction::Continue,
    },
    Command {
        name: "compact",
        title: "compact",
        category: "session",
        description: "Summarize earlier context to free up the window.",
        action_id: None,
        action: CommandAction::Compact,
    },
    Command {
        name: "history",
        title: "history",
        category: "prompt",
        description: "Search and recall a previous prompt.",
        action_id: Some(crate::keybindings::ACTION_HISTORY_OPEN),
        action: CommandAction::OpenPromptHistory,
    },
    Command {
        name: "agents",
        title: "switch",
        category: "agent",
        description: "Switch which agent's transcript is shown.",
        action_id: Some(crate::keybindings::ACTION_AGENT_PICKER),
        action: CommandAction::OpenAgentPicker,
    },
    Command {
        name: "settings",
        title: "settings",
        category: "aj",
        description: "Open the settings window.",
        action_id: None,
        action: CommandAction::OpenSettings,
    },
    Command {
        name: "project-settings",
        title: "project settings",
        category: "aj",
        description: "Open the per-project settings window (layered over user settings).",
        action_id: None,
        action: CommandAction::OpenProjectSettings,
    },
    Command {
        name: "skills",
        title: "skills",
        category: "aj",
        description: "List discovered skills; toggle to enable or disable.",
        action_id: None,
        action: CommandAction::OpenSkills,
    },
    Command {
        name: "help",
        title: "help",
        category: "aj",
        description: "Show the command reference.",
        action_id: None,
        action: CommandAction::Help,
    },
    Command {
        name: "palette",
        title: "palette",
        category: "aj",
        description: "Open the command palette.",
        action_id: Some(crate::keybindings::ACTION_PALETTE_OPEN),
        action: CommandAction::OpenCommandPalette,
    },
    Command {
        name: "quit",
        title: "quit",
        category: "aj",
        description: "Exit the interactive session.",
        action_id: None,
        action: CommandAction::Quit,
    },
];

/// Snapshot the model catalog into a flat vector for sharing with
/// the [`CommandAction::OpenModelSelector`] overlay. Loads from
/// [`ModelRegistry::load`] (bundled seed plus optional user cache,
/// plus overrides) and flattens by provider in catalog order so the
/// resulting list preserves the registry's intentional ordering.
pub fn load_model_catalog() -> anyhow::Result<Arc<Vec<ModelInfo>>> {
    Ok(model_catalog(&ModelRegistry::try_load(
        aj_conf::aj_home().as_deref(),
    )?))
}

/// Flatten an existing registry in provider/catalog order.
pub(crate) fn model_catalog(registry: &ModelRegistry) -> Arc<Vec<ModelInfo>> {
    let mut models = Vec::new();
    for provider in registry.providers() {
        for info in registry.models(provider) {
            models.push(info.clone());
        }
    }
    Arc::new(models)
}

/// What the host does when a command is chosen from the palette (or
/// triggered by its keyboard shortcut).
///
/// The interactive host applies the action: opening an overlay,
/// mutating agent state inline, or surfacing a notice.
///
/// A few variants are internal dispatch targets rather than catalog
/// commands: they carry data, are emitted by the host (not chosen by
/// the user), and are absent from [`COMMANDS`]. `OpenTaskOutput` is
/// one, dispatched by the agent picker drilling into a task's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandAction {
    Goal,
    /// Open the global command palette overlay.
    OpenCommandPalette,
    /// Open the thinking-effort selector overlay. The current level
    /// is highlighted. `Esc` cancels, `Enter` applies. The choice
    /// affects the current session only. Use the settings window to
    /// change the default for new sessions.
    OpenThinkingSelector,
    /// Choose session-only speed, shared by Main and Oracle or overridden for a sub-thread.
    OpenSpeedSelector,
    /// Open the model selector overlay. The current model is
    /// pre-selected. `Esc` cancels, `Enter` applies. The choice
    /// affects the current session only. Use the settings window to
    /// change the default for new sessions.
    OpenModelSelector,
    /// Choose the model for this session's Oracle consultations.
    OpenOracleModelSelector,
    /// Choose reasoning effort for this session's Oracle consultations.
    OpenOracleThinkingSelector,
    /// Choose a session-specific account for the viewed model's provider.
    OpenAccountSelector,
    /// Open the OAuth provider/account picker. Adding an account opens the login
    /// dialog, which prompts for a label before OAuth begins when the provider
    /// is already configured.
    OpenLoginSelector,
    /// Open the logout account picker over stored credentials. Removing a
    /// default account with siblings requires choosing a replacement default or
    /// explicitly removing the complete provider account set.
    OpenLogoutSelector,
    /// Open the labeled-account picker for changing a provider's store default.
    OpenDefaultAccountSelector,
    /// Open the read-only authentication-status overlay. It lists provider-level
    /// credential sources and one row per stored account, marking the default.
    OpenAuthStatus,
    /// Open the read-only usage overlay listing each provider's plan
    /// usage and rate-limit windows. The reports load asynchronously
    /// after the overlay opens.
    OpenUsageStatus,
    /// Open the read-only session-info overlay: the current session's
    /// id, on-disk path, message and tool-call counts, and recorded
    /// settings. Read-only, so it's safe mid-turn.
    OpenSessionInfo,
    /// Open the session selector overlay. The currently-active
    /// session is pre-selected; `Enter` swaps the agent over to the
    /// chosen session, `Esc` cancels.
    OpenSessionSelector,
    /// Open the session-tree overlay: the current session's branch
    /// structure, one row per segment. `Enter` switches the active
    /// branch to the chosen segment's tip (a no-op on the current
    /// tip); `Esc` cancels. Opening is read-only.
    OpenSessionTree,
    /// Open the one-line editor for the focused session's tag,
    /// prefilled with the label it currently carries. `Enter` sets it
    /// (an empty submission clears it), `Esc` cancels. A label the
    /// store would refuse is reported and changes nothing.
    OpenSessionTag,
    /// Open the current branch's environment as editable settings rows.
    OpenSessionEnv,
    /// Archive the focused session, or unarchive one that is archived.
    ///
    /// Display metadata only: the log, the lock and any turn in flight are
    /// untouched, so this is never refused for being busy. An archived
    /// session leaves the default views and stays reachable by name.
    ArchiveSession,
    /// Open the prompt-history search overlay. `Enter` recalls the
    /// chosen prompt into the editor; `Esc` cancels.
    OpenPromptHistory,
    /// Open the agent picker overlay. `Enter` switches the chat view
    /// to the chosen agent's transcript; `Esc` cancels.
    OpenAgentPicker,
    /// Open the read-only output viewer for a background bash task,
    /// drilled into from the agent picker. Not a catalog command: it
    /// carries the task id and is dispatched only by the picker's
    /// confirm, never surfaced in the palette or help.
    OpenTaskOutput {
        id: usize,
    },
    /// Open the settings window overlay. Changes apply (and persist
    /// to `config.toml`) as the user makes them; `Esc` closes.
    OpenSettings,
    /// Open the per-project settings window overlay. Edits the
    /// project's `<git-root>/.aj/config.toml`, layered over the user
    /// settings; rows the project doesn't set show the inherited user
    /// value muted, and a key clears a project override. `Esc` closes.
    OpenProjectSettings,
    /// Open the skills window overlay listing every discovered skill.
    /// Toggles persist to the `disabled_skills` config option as the
    /// user makes them; `Esc` closes.
    OpenSkills,
    /// Render the current session to a self-contained HTML file under
    /// `~/.aj/exports/` and surface the path as a notice. Read-only, so
    /// it's safe mid-turn.
    ExportHtml,
    /// Start a fresh session. The current session is preserved on
    /// disk; the host creates a new [`SessionLog`], swaps it
    /// in, seeds the agent's transcript empty, and clears the
    /// scrollback.
    NewSession,
    /// Compact the current session: summarize earlier context and
    /// reseed the agent with the reduced transcript. The interactive
    /// loop intercepts this action and runs it as a tracked task (it
    /// owns the turn machinery `handle_command` lacks), so the
    /// `handle_command` arm for it is a no-op.
    Compact,
    /// Resume the main agent's interrupted turn.
    Continue,
    /// Show the command reference. The host opens the help overlay
    /// listing every entry in [`COMMANDS`].
    Help,
    /// User asked to quit. The host breaks out of its main loop.
    Quit,
}

/// One row in the thinking-level catalog.
///
/// Held as a static so the selector overlay and the status-notice
/// formatter share the same human-readable descriptions without
/// duplicating the table.
pub struct ThinkingOption {
    pub name: &'static str,
    pub description: &'static str,
    pub config: Option<ThinkingConfig>,
}

/// Levels offered by the thinking selector, in the order the user
/// sees them. `off` first because it's the cheapest option; the rest
/// ascend in cost.
pub const THINKING_LEVELS: &[ThinkingOption] = &[
    ThinkingOption {
        name: "off",
        description: "No extended reasoning",
        config: None,
    },
    ThinkingOption {
        name: "minimal",
        description: "Minimal thinking effort",
        config: Some(ThinkingConfig::Minimal),
    },
    ThinkingOption {
        name: "low",
        description: "Light thinking effort",
        config: Some(ThinkingConfig::Low),
    },
    ThinkingOption {
        name: "medium",
        description: "Moderate thinking effort",
        config: Some(ThinkingConfig::Medium),
    },
    ThinkingOption {
        name: "high",
        description: "Deep thinking effort",
        config: Some(ThinkingConfig::High),
    },
    ThinkingOption {
        name: "xhigh",
        description: "Extended-deep thinking effort",
        config: Some(ThinkingConfig::XHigh),
    },
    ThinkingOption {
        name: "max",
        description: "Maximum thinking effort",
        config: Some(ThinkingConfig::Max),
    },
];

/// Render a [`ThinkingConfig`] back to its catalog name. Used by
/// the selector to highlight the currently-active level on open
/// and by status notices like `Thinking level: medium`. Delegates
/// to [`aj_models::thinking_config_name`], the canonical vocabulary.
pub fn thinking_level_name(level: &Option<ThinkingConfig>) -> &'static str {
    aj_models::thinking_config_name(level.as_ref())
}

/// The catalog rows `model` offers, filtered against
/// [`aj_models::registry::supported_thinking_levels`] and kept in the
/// canonical display order. Levels are matched by name, the vocabulary
/// both the catalog rows and the wire enum share.
pub fn thinking_levels_for(model: &ModelInfo) -> Vec<&'static ThinkingOption> {
    let supported = aj_models::registry::supported_thinking_levels(model);
    THINKING_LEVELS
        .iter()
        .filter(|row| supported.iter().any(|level| level.as_str() == row.name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_level_name_round_trips() {
        for level in THINKING_LEVELS {
            assert_eq!(thinking_level_name(&level.config), level.name);
        }
    }
}
