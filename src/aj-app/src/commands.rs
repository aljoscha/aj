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
        name: "thread-goal",
        title: "goal",
        category: "thread",
        description: "Set, pause or clear this thread's goal.",
        action_id: None,
        action: CommandAction::Goal,
    },
    Command {
        name: "thinking",
        title: "thinking effort",
        category: "agent",
        description: "Set the focused agent's thinking effort for this thread.",
        action_id: None,
        action: CommandAction::OpenThinkingSelector,
    },
    Command {
        name: "speed",
        title: "speed",
        category: "agent",
        description: "Set response speed for this thread.",
        action_id: None,
        action: CommandAction::OpenSpeedSelector,
    },
    Command {
        name: "model",
        title: "model",
        category: "agent",
        description: "Use a different model for the focused agent in this thread.",
        action_id: None,
        action: CommandAction::OpenModelSelector,
    },
    Command {
        name: "oracle-model",
        title: "oracle model",
        category: "agent",
        description: "Set this thread's Oracle model, from the next turn.",
        action_id: None,
        action: CommandAction::OpenOracleModelSelector,
    },
    Command {
        name: "oracle-thinking",
        title: "oracle thinking effort",
        category: "agent",
        description: "Set this thread's Oracle thinking effort, from the next turn.",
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
        description: "Choose an account for this thread.",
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
        name: "thread-switch",
        title: "switch",
        category: "thread",
        description: "Find and view a thread.",
        action_id: None,
        action: CommandAction::OpenThreadSelector,
    },
    Command {
        name: "session-new",
        title: "new",
        category: "session",
        description: "Start a new session.",
        action_id: Some(crate::keybindings::ACTION_SESSION_NEW),
        action: CommandAction::NewSession,
    },
    Command {
        name: "thread-tree",
        title: "tree",
        category: "thread",
        description: "Explore related threads and jump to a fork point.",
        action_id: None,
        action: CommandAction::OpenThreadTree,
    },
    Command {
        name: "thread-info",
        title: "info",
        category: "thread",
        description: "Show activity, token usage, cost and settings for this thread.",
        action_id: None,
        action: CommandAction::OpenThreadInfo,
    },
    Command {
        name: "thread-fork",
        title: "fork",
        category: "thread",
        description: "Start a thread after the last completed assistant reply.",
        action_id: None,
        action: CommandAction::ForkThread,
    },
    Command {
        name: "thread-tag",
        title: "tag",
        category: "thread",
        description: "Name this thread.",
        action_id: Some(crate::keybindings::ACTION_THREAD_TAG),
        action: CommandAction::OpenThreadTag,
    },
    Command {
        name: "thread-environment",
        title: "environment",
        category: "thread",
        description: "Add, edit, or remove environment variables on this thread.",
        action_id: None,
        action: CommandAction::OpenThreadEnv,
    },
    Command {
        name: "thread-archive",
        title: "archive",
        category: "thread",
        description: "Hide this thread from the sidebar, or show it again.",
        action_id: Some(crate::keybindings::ACTION_THREAD_ARCHIVE),
        action: CommandAction::ArchiveThread,
    },
    Command {
        name: "session-archive",
        title: "archive",
        category: "session",
        description: "Hide the whole session group, or show it again.",
        action_id: None,
        action: CommandAction::ArchiveSession,
    },
    Command {
        name: "thread-delete",
        title: "delete",
        category: "thread",
        description: "Permanently delete this thread. Keep history other threads need.",
        action_id: None,
        action: CommandAction::DeleteThread,
    },
    Command {
        name: "session-delete",
        title: "delete",
        category: "session",
        description: "Permanently delete this session and all its threads.",
        action_id: None,
        action: CommandAction::DeleteSession,
    },
    Command {
        name: "session-export",
        title: "export",
        category: "session",
        description: "Export this session to a shareable HTML file.",
        action_id: None,
        action: CommandAction::ExportHtml,
    },
    Command {
        name: "thread-continue",
        title: "continue",
        category: "thread",
        description: "Resume a turn that was interrupted, without a new message.",
        action_id: None,
        action: CommandAction::Continue,
    },
    Command {
        name: "thread-compact",
        title: "compact",
        category: "thread",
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
        name: "agent-view",
        title: "view",
        category: "agent",
        description: "Choose which agent's transcript to view.",
        action_id: Some(crate::keybindings::ACTION_AGENT_VIEW),
        action: CommandAction::OpenAgentView,
    },
    Command {
        name: "settings",
        title: "settings",
        category: "aj",
        description: "Change your default settings.",
        action_id: None,
        action: CommandAction::OpenSettings,
    },
    Command {
        name: "project-settings",
        title: "project settings",
        category: "aj",
        description: "Override settings for this project.",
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
        description: "List commands and key bindings.",
        action_id: None,
        action: CommandAction::Help,
    },
    Command {
        name: "palette",
        title: "palette",
        category: "aj",
        description: "Search and run commands.",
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
    /// affects the current thread only. Use the settings window to
    /// change the default for new sessions.
    OpenThinkingSelector,
    /// Choose thread-only speed, shared by Main and Oracle or overridden for a sub-thread.
    OpenSpeedSelector,
    /// Open the model selector overlay. The current model is
    /// pre-selected. `Esc` cancels, `Enter` applies. The choice
    /// affects the current thread only. Use the settings window to
    /// change the default for new sessions.
    OpenModelSelector,
    /// Choose the model for this thread's Oracle consultations.
    OpenOracleModelSelector,
    /// Choose reasoning effort for this thread's Oracle consultations.
    OpenOracleThinkingSelector,
    /// Choose a thread-specific account for the viewed model's provider.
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
    /// Open the read-only thread-info overlay: the current thread's
    /// id, on-disk path, message and tool-call counts, and recorded
    /// settings. Read-only, so it's safe mid-turn.
    OpenThreadInfo,
    OpenThreadTree,
    /// Open the thread selector with the current thread preselected.
    /// Enter changes the viewed thread.
    /// Esc cancels.
    OpenThreadSelector,
    /// Prepare a fork after the last completed assistant reply.
    ForkThread,
    /// Open the one-line editor for the focused sidebar row's name,
    /// prefilled with the label it currently carries. `Enter` sets it
    /// (an empty submission clears it), `Esc` cancels. A label the
    /// store would refuse is reported and changes nothing.
    OpenThreadTag,
    /// Open the current thread's environment as editable settings rows.
    OpenThreadEnv,
    /// Archive the focused thread, or unarchive one that is archived.
    ///
    /// Display metadata only: the log, the lock and any turn in flight are
    /// untouched, so this is never refused for being busy. An archived
    /// session leaves the default views and stays reachable by name.
    ArchiveThread,
    /// Archive or unarchive the session group, preserving thread markers.
    ArchiveSession,
    /// Preview permanent deletion and ask for confirmation.
    DeleteThread,
    DeleteSession,
    /// Open the prompt-history search overlay. `Enter` recalls the
    /// chosen prompt into the editor; `Esc` cancels.
    OpenPromptHistory,
    /// Open the agent picker overlay. `Enter` switches the chat view
    /// to the chosen agent's transcript; `Esc` cancels.
    OpenAgentView,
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
    /// Start a fresh session draft without stopping work on the session
    /// the client leaves. Its first prompt or goal makes it durable.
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
/// Held as a static so the selector overlay and the settings window share
/// one table.
pub struct ThinkingOption {
    pub name: &'static str,
    /// Shown beside the name. Empty where it would only restate the name.
    pub description: &'static str,
    pub config: Option<ThinkingConfig>,
}

/// Levels offered by the thinking selector, in the order the user
/// sees them. `off` first because it's the cheapest option; the rest
/// ascend in cost.
pub const THINKING_LEVELS: &[ThinkingOption] = &[
    ThinkingOption {
        name: "off",
        description: "No thinking",
        config: None,
    },
    ThinkingOption {
        name: "minimal",
        description: "",
        config: Some(ThinkingConfig::Minimal),
    },
    ThinkingOption {
        name: "low",
        description: "",
        config: Some(ThinkingConfig::Low),
    },
    ThinkingOption {
        name: "medium",
        description: "",
        config: Some(ThinkingConfig::Medium),
    },
    ThinkingOption {
        name: "high",
        description: "",
        config: Some(ThinkingConfig::High),
    },
    ThinkingOption {
        name: "xhigh",
        description: "",
        config: Some(ThinkingConfig::XHigh),
    },
    ThinkingOption {
        name: "max",
        description: "",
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
    fn command_captions_express_scope_and_distinguish_navigation() {
        for (action, category, title) in [
            (CommandAction::Goal, "thread", "goal"),
            (CommandAction::ForkThread, "thread", "fork"),
            (CommandAction::OpenThreadTag, "thread", "tag"),
            (CommandAction::OpenThreadEnv, "thread", "environment"),
            (CommandAction::DeleteThread, "thread", "delete"),
            (CommandAction::DeleteSession, "session", "delete"),
            (CommandAction::ArchiveThread, "thread", "archive"),
            (CommandAction::Continue, "thread", "continue"),
            (CommandAction::Compact, "thread", "compact"),
            (CommandAction::OpenThreadSelector, "thread", "switch"),
            (CommandAction::OpenAgentView, "agent", "view"),
            (CommandAction::ArchiveSession, "session", "archive"),
            (CommandAction::ExportHtml, "session", "export"),
            (CommandAction::NewSession, "session", "new"),
        ] {
            let command = COMMANDS
                .iter()
                .find(|command| command.action == action)
                .unwrap();
            assert_eq!(
                (command.category, command.title),
                (category, title),
                "{action:?}"
            );
        }
        let captions: std::collections::BTreeSet<_> = COMMANDS
            .iter()
            .map(|command| (command.category, command.title))
            .collect();
        assert_eq!(
            captions.len(),
            COMMANDS.len(),
            "palette captions route actions uniquely"
        );
    }

    #[test]
    fn thinking_level_name_round_trips() {
        for level in THINKING_LEVELS {
            assert_eq!(thinking_level_name(&level.config), level.name);
        }
    }
}
