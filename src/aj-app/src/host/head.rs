//! Detached thread preparation and explicit thread entries.
use aj_session::LogEntryKind;

use super::*;

/// Build against private account choices. Cloning the runtime alone would
/// leave its lazy credential resolvers attached to the live thread.
pub(super) async fn prepare(
    mut run: RunConfigSnapshot,
    historical: &aj_session::SessionSettings,
    shared: &HostShared,
    changes: &aj_wire::ThreadChanges,
) -> Result<RunConfigSnapshot, HostError> {
    let auth = &shared.auth;
    run.accounts = crate::model::SessionAccounts::default();
    run.accounts.replace(historical.accounts.clone());
    run.bind_accounts(auth);
    if let Some(restore) = &shared.restore {
        let detached = Arc::new(StdMutex::new(run));
        crate::session_setup::restore_session_settings(&detached, historical, restore);
        run = detached.lock().expect("run config mutex poisoned").clone();
    }
    if changes.settings.account.is_some() {
        return Err(HostError::Invalid(
            "thread settings.account is not supported. Use accounts instead.".into(),
        ));
    }
    if changes.settings.thinking_display.is_some() {
        return Err(HostError::Invalid(
            "thinking_display is a live-only setting".into(),
        ));
    }
    if changes.settings != SessionSettings::default() {
        run = apply_settings(run, Some(&changes.settings), &shared.catalog, auth, true)?;
    }
    for (provider, account) in &changes.accounts {
        crate::model::validate_account_selection(auth, provider, account.as_deref())
            .await
            .map_err(HostError::Invalid)?;
        run.accounts.set(provider, account.clone());
    }
    run.bind_accounts(auth);
    Ok(run)
}

/// The explicit changes stored with a fork's first durable action.
pub(super) fn entries(
    changes: &aj_wire::ThreadChanges,
    run: &RunConfigSnapshot,
) -> Vec<LogEntryKind> {
    let mut entries = Vec::new();
    let settings = run.settings();
    if let Some(model) = &changes.settings.oracle_model {
        entries.push(LogEntryKind::OracleModelChange {
            provider: model.api.to_string(),
            model_id: model.name.to_string(),
        });
    }
    if let Some(effort) = &changes.settings.oracle_thinking {
        entries.push(LogEntryKind::OracleThinkingChange {
            level: effort.to_string(),
        });
    }
    if let Some(verbosity) = &changes.settings.oracle_verbosity {
        entries.push(LogEntryKind::OracleVerbosityChange {
            verbosity: verbosity.to_string(),
        });
    }
    if changes.settings.model.is_some() {
        entries.push(LogEntryKind::ModelChange {
            provider: settings.provider.to_string(),
            model_id: settings.model_id.to_string(),
            context_window: settings.context_window,
        });
    }
    if changes.settings.thinking.is_some() {
        entries.push(LogEntryKind::ThinkingChange {
            level: settings.thinking.to_string(),
        });
    }
    if changes.settings.speed.is_some() {
        entries.push(LogEntryKind::SpeedChange {
            speed: settings.speed.to_string(),
        });
    }
    if changes.settings.verbosity.is_some() {
        entries.push(LogEntryKind::VerbosityChange {
            verbosity: settings.verbosity.to_string(),
        });
    }
    for (provider, account) in &changes.accounts {
        entries.push(LogEntryKind::AccountChange {
            provider: provider.to_string(),
            account: account.as_deref().map(str::to_string),
        });
    }
    entries
}

/// Resolve a fork point against `log` to the entry the new thread continues from.
///
/// A `before` target answers its entry's parent, which is what makes a thread
/// replace the message it was taken from rather than continue after it. An
/// entry the session does not have is a 404, and one with no parent is refused:
/// branching before a root would leave the session with no history at all,
/// and no transcript gesture can legitimately ask for it.
pub(super) fn resolve_target(
    log: &aj_session::SessionLog,
    target: &ForkPoint,
) -> Result<String, HostError> {
    let (ForkPoint::Entry(id) | ForkPoint::Before(id)) = target;
    let found = log
        .find_on_path(id)
        .map_err(internal)?
        .ok_or_else(|| HostError::UnknownEntry(id.clone()))?;
    let entry = match target {
        ForkPoint::Entry(_) => id.clone(),
        ForkPoint::Before(_) => found.parent_id.ok_or_else(|| {
            HostError::Invalid(format!(
                "entry {id} starts the session, so there is nothing before it"
            ))
        })?,
    };
    log.validate_head(&entry).map_err(|err| match err {
        aj_session::SessionError::InvalidHead(_) => HostError::Invalid(match target {
            ForkPoint::Entry(_) => format!("entry {id} cannot anchor a user thread"),
            ForkPoint::Before(_) => {
                format!("cannot fork before entry {id}: its parent cannot anchor a user thread")
            }
        }),
        other => internal(other),
    })?;
    Ok(entry)
}
