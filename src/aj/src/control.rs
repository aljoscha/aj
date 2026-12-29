//! The transport boundary the interactive shell sits on.
//!
//! The frontend is a client of a session host either way.
//! [`Control`] is the seam where "in process" and "over HTTP" stop mattering:
//! one async surface covering exactly what the drive loop needs, with a
//! [`Stream`] of frames behind it. Everything above this module is written
//! once and runs in both modes.
//!
//! The vocabulary is the host's own: [`aj_app::host::Command`] is the one
//! command language, and the remote arm translates it into the wire requests
//! rather than the shell knowing two dialects. What the arms do
//! *not* share is how a loss reads: a remote stream reports the transport
//! failure behind it, an in-process one just ends, which is why
//! [`ControlFrame`] separates the two and [`ControlError`] keeps "the peer
//! refused this" apart from "the transport failed". The recovery is the same
//! either way, a re-attach with a cursor.

use std::collections::BTreeMap;

use aj_agent::events::AgentId;
use aj_agent::tool::TaskId;
use aj_app::host::{
    AttachRequest, Attachment, Command, CommandOutcome, CreateError, HostError, QueueOp,
    SessionHost, SettingsAxis, SettingsChange,
};
use aj_app::session_setup::thinking_display_name;
use aj_models::types::UserContent;
use aj_models::{speed_name, thinking_config_name, verbosity_name};
use aj_session::ThreadId;
use aj_wire::{
    AccountList, AccountRequest, ArchiveRequest, CancelRequest, CompactRequest,
    CreateSessionRequest, EnvRequest, Frame, KillAgentRequest, ModelSelection, PromptInput,
    PromptRequest, QueueOperation, QueueRequest, SessionList, SessionSettings, SettingsRequest,
    SteerRequest, TagRequest,
};
use futures::{FutureExt, StreamExt};
use reqwest::StatusCode;

use crate::remote::{RemoteClient, RemoteCommand, RemoteError, RemoteEvents};

/// A session is an exact address. Only thread IDs can be abbreviated.
/// If the same thread was imported on two hosts, even a full UUID needs
/// a host qualifier.
fn resolve_target(
    rows: &[aj_wire::SessionSummary],
    id: &str,
) -> anyhow::Result<(String, Option<ThreadId>)> {
    let (host, key) = id
        .rsplit_once(':')
        .map_or((None, id), |(host, key)| (Some(host), key));
    let full = key.parse::<ThreadId>().ok();
    let suffix = (8..32).contains(&key.len()) && key.bytes().all(|c| c.is_ascii_hexdigit());
    let mut found = None;
    for row in rows {
        if row.id == id {
            anyhow::ensure!(found.is_none(), "ambiguous target {id:?}");
            found = Some((row.id.clone(), None));
        }
        if host.is_some() && row.id.rsplit_once(':').map(|(h, _)| h) != host {
            continue;
        }
        for thread in &row.threads {
            let matches = Some(thread.id) == full
                || (suffix
                    && thread.id.simple().to_string()[32 - key.len()..].eq_ignore_ascii_case(key));
            if matches {
                anyhow::ensure!(
                    found.is_none(),
                    "ambiguous target {id:?}. Supply a longer thread ID or qualify it with HOST:ID."
                );
                found = Some((row.id.clone(), Some(thread.id)));
            }
        }
    }
    found.ok_or_else(|| {
        anyhow::anyhow!(
            "unknown session {id:?} or thread. Use a full ID or at least eight thread ID digits."
        )
    })
}

/// Why a control operation did not do what was asked.
///
/// Its transparent arms preserve the source diagnostic. Presentation callers
/// choose whether a remote status wrapper is useful transport context or
/// should be stripped so a refusal reads the same locally and over the wire.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ControlError {
    // Transparent, so the wrapper adds no layer of its own to the diagnostic
    // or its error chain.
    #[error(transparent)]
    Host(#[from] HostError),
    #[error(transparent)]
    Remote(#[from] RemoteError),
    /// The peer created the session and could not apply everything the
    /// create asked for afterwards (see [`aj_app::host::PartialCreate`]).
    ///
    /// Apart from the refusals because the session exists: a caller opens it
    /// and says what did not stick rather than reporting a create that
    /// failed. Both arms report it the same way, the local one off the
    /// host's error and the remote one off the field the create response
    /// carries, so the wording is the host's either way.
    #[error("{message}")]
    PartialCreate { session: String, message: String },
    #[error("{0}")]
    Preview(String),
}

impl From<CreateError> for ControlError {
    fn from(err: CreateError) -> Self {
        match err {
            // A refused create is an ordinary host refusal and reads as one.
            CreateError::Refused(err) => Self::Host(err),
            CreateError::Incomplete(partial) => Self::PartialCreate {
                session: partial.session.clone(),
                message: partial.to_string(),
            },
        }
    }
}

impl ControlError {
    /// A refusal before mutation, unlike an internal, gateway, or transport
    /// failure whose outcome a caller must refresh before retrying.
    pub(crate) fn mutation_refused(&self) -> bool {
        match self {
            Self::Host(error) => !matches!(error, HostError::Internal(_)),
            Self::Remote(error) => matches!(
                error.status(),
                Some(
                    StatusCode::BAD_REQUEST
                        | StatusCode::NOT_FOUND
                        | StatusCode::CONFLICT
                        | StatusCode::UNAUTHORIZED
                        | StatusCode::FORBIDDEN
                )
            ),
            Self::PartialCreate { .. } | Self::Preview(_) => false,
        }
    }

    /// Whether the peer refused because its current state conflicts with the
    /// request: a turn in flight or background work live (the wire's 409).
    ///
    /// This is the one distinction a caller acts on rather than just displays,
    /// because a busy refusal has a local remedy to name (the chord that
    /// cancels the turn). Everything else, a transport failure included, is
    /// reported in the peer's own words.
    pub(crate) fn conflict(&self) -> bool {
        match self {
            Self::Host(HostError::Conflict { .. }) => true,
            // A create that minted its session is not a refusal at all, so
            // none of these predicates hold for it.
            Self::Host(_) | Self::PartialCreate { .. } | Self::Preview(_) => false,
            Self::Remote(err) => err.status() == Some(StatusCode::CONFLICT),
        }
    }

    /// Whether the peer does not know an entry the request named (the wire's
    /// 404 `unknown_entry`).
    pub(crate) fn unknown_entry(&self) -> bool {
        match self {
            Self::Host(HostError::UnknownEntry(_)) => true,
            Self::Host(_) | Self::PartialCreate { .. } | Self::Preview(_) => false,
            Self::Remote(err) => err.code() == Some("unknown_entry"),
        }
    }

    /// Whether the peer does not know the endpoint the request named (the
    /// wire's 404 `unknown_endpoint`).
    ///
    /// Told apart from an unknown entry because it says nothing about the
    /// session: the peer does not serve the feature being asked for. This is
    /// how a client learns what a peer supports. It attempts the route and,
    /// on this answer, shows the user a notice that the host lacks the
    /// feature. Asking per request is what lets one answer hold for a host
    /// behind a gateway as well as for a direct peer.
    pub(crate) fn unknown_endpoint(&self) -> bool {
        match self {
            // A host in this process has every endpoint this process knows.
            Self::Host(_) | Self::PartialCreate { .. } | Self::Preview(_) => false,
            Self::Remote(err) => err.code() == Some("unknown_endpoint"),
        }
    }

    /// Whether the peer refused the request as malformed (the wire's 400).
    ///
    /// Told apart from the other refusals because the host's message quotes
    /// the entry id it was given, which a user has never seen. A caller that
    /// knows what it asked for can say it in its own words.
    pub(crate) fn invalid(&self) -> bool {
        match self {
            Self::Host(HostError::Invalid(_)) => true,
            Self::Host(_) | Self::PartialCreate { .. } | Self::Preview(_) => false,
            Self::Remote(err) => err.status() == Some(StatusCode::BAD_REQUEST),
        }
    }

    /// Whether a create was refused for naming no host on a peer that serves
    /// several (the `ambiguous_host` code).
    ///
    /// Only a gateway answers this, and only to a client that did not say which
    /// host it meant, so a caller that cannot ask a user says how to name one
    /// instead of relaying a refusal with no remedy in it.
    pub(crate) fn ambiguous_host(&self) -> bool {
        match self {
            Self::Host(_) | Self::PartialCreate { .. } | Self::Preview(_) => false,
            Self::Remote(err) => err.code() == Some("ambiguous_host"),
        }
    }
}

/// Sessions per preview request. Small enough that the first rows of the
/// browser fill within one round trip, large enough that a store of hundreds
/// of sessions is a few dozen requests rather than one per row.
const PREVIEW_BATCH: usize = 16;

/// The host this frontend drives.
#[derive(Clone)]
pub(crate) enum Control {
    Local(LocalControl),
    Remote(RemoteControl),
}

/// The in-process host: this process owns the sessions it renders.
#[derive(Clone)]
pub(crate) struct LocalControl {
    host: SessionHost,
}

/// A host reached over the control port.
#[derive(Clone)]
pub(crate) struct RemoteControl {
    client: RemoteClient,
}

impl Control {
    pub(crate) fn local(host: SessionHost) -> Self {
        Self::Local(LocalControl { host })
    }

    pub(crate) fn remote(client: RemoteClient) -> Self {
        Self::Remote(RemoteControl { client })
    }

    /// Resolve a stored target before constructing its client. None confirms a draft.
    pub(crate) async fn open_target(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<Option<ThreadId>, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.open_target(session, thread).await?),
            Self::Remote(remote) => Ok(remote.client.open_target(session, thread).await?),
        }
    }

    /// The host's credential metadata: providers, status rows and stored
    /// labels, never the credentials themselves.
    pub(crate) async fn credential_overview(
        &self,
        session: &str,
    ) -> Result<aj_wire::CredentialOverview, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.credential_overview(session).await?),
            Self::Remote(remote) => Ok(remote.client.credential_overview(session).await?),
        }
    }

    /// Account choices for every provider advertised by the host, including
    /// providers using an environment key rather than a stored account.
    pub(crate) async fn account_overview(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        additional_providers: &[String],
    ) -> Result<(aj_wire::CredentialOverview, Vec<AccountList>), ControlError> {
        let overview = self.credential_overview(session).await?;
        let providers: std::collections::BTreeSet<_> = overview
            .statuses
            .iter()
            .map(|status| status.provider_id.as_str())
            .chain(overview.stored.keys().map(String::as_str))
            .chain(
                overview
                    .oauth_providers
                    .iter()
                    .map(|provider| provider.id.as_str()),
            )
            .chain(additional_providers.iter().map(String::as_str))
            .collect();
        // One read per provider, all in flight at once. Results keep the
        // providers' order, and the first failure fails the overview.
        let accounts = futures::future::try_join_all(
            providers
                .into_iter()
                .map(|provider| self.accounts_at(session, thread, Some(provider))),
        )
        .await?;
        Ok((overview, accounts))
    }

    /// Change the host's credential store: store a login this client ran,
    /// log out, or pick a default account.
    pub(crate) async fn mutate_credentials(
        &self,
        session: &str,
        mutation: aj_wire::CredentialMutation,
    ) -> Result<aj_wire::CredentialOutcome, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.mutate_credentials(session, mutation).await?),
            Self::Remote(remote) => {
                Ok(remote.client.mutate_credentials(session, &mutation).await?)
            }
        }
    }

    /// The in-process host, `None` in connect mode.
    ///
    /// For the two things only a local run can do: serving a control port
    /// over the very host it renders, and the usage read behind the exit
    /// banner. Everything else goes through this type's own surface, so that
    /// both modes share one path.
    pub(crate) fn host(&self) -> Option<&SessionHost> {
        match self {
            Self::Local(local) => Some(&local.host),
            Self::Remote(_) => None,
        }
    }

    /// Whether this frontend is a remote client, which is what decides
    /// whether a gesture with no wire equivalent is refused and
    /// whether a re-attach that fails can be waited out (only this process's
    /// own host cannot be).
    pub(crate) fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }

    /// The url this host was dialed at, `None` for the in-process one.
    pub(crate) fn base_url(&self) -> Option<&str> {
        match self {
            Self::Local(_) => None,
            Self::Remote(remote) => Some(remote.client.base()),
        }
    }

    /// Apply one mutation to `session`.
    pub(crate) async fn command(
        &self,
        session: &str,
        command: Command,
    ) -> Result<CommandOutcome, ControlError> {
        match self {
            Self::Local(local) => {
                let mut command = command;
                if let Command::Settings(change) = &mut command
                    && let SettingsAxis::Model(info) = &change.axis
                {
                    change.axis = SettingsAxis::Model(local.host.resolve_model_selection(
                        &ModelSelection {
                            api: info.provider.clone(),
                            name: info.id.clone(),
                            url: None,
                        },
                    )?);
                }
                Ok(local.host.command(session, command).await?)
            }
            Self::Remote(remote) => Ok(remote
                .client
                .command(session, &wire_command(command))
                .await?),
        }
    }

    pub(crate) async fn command_at(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        command: Command,
    ) -> Result<CommandOutcome, ControlError> {
        match thread {
            Some(thread) => {
                self.thread_command(
                    &aj_wire::ThreadAddress {
                        session: session.to_owned(),
                        thread,
                    },
                    command,
                )
                .await
            }
            None => self.command(session, command).await,
        }
    }

    /// Execute against an immutable thread address, independent of UI focus.
    pub(crate) async fn thread_command(
        &self,
        address: &aj_wire::ThreadAddress,
        command: Command,
    ) -> Result<CommandOutcome, ControlError> {
        match self {
            Self::Local(local) => {
                let mut command = command;
                if let Command::Settings(change) = &mut command
                    && let SettingsAxis::Model(info) = &change.axis
                {
                    change.axis = SettingsAxis::Model(local.host.resolve_model_selection(
                        &ModelSelection {
                            api: info.provider.clone(),
                            name: info.id.clone(),
                            url: None,
                        },
                    )?);
                }
                let thread = local
                    .host
                    .checked_thread(&address.session, address.thread)?;
                Ok(local.host.thread_command(thread, command).await?)
            }
            Self::Remote(remote) => Ok(remote
                .client
                .thread_command(address, &wire_command(command))
                .await?),
        }
    }

    /// Preview or confirm deletion. No thread means the entire session,
    /// never the default thread.
    pub(crate) async fn delete(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        confirm: Option<&aj_wire::Deletion>,
    ) -> Result<aj_wire::Deletion, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.delete(session, thread, confirm).await?),
            Self::Remote(remote) => Ok(remote.client.delete(session, thread, confirm).await?),
        }
    }

    pub(crate) async fn fork(
        &self,
        address: &aj_wire::ThreadAddress,
        request: aj_wire::ForkRequest,
    ) -> Result<aj_wire::ThreadCreated, ControlError> {
        match self {
            Self::Local(local) => {
                let thread = local
                    .host
                    .checked_thread(&address.session, address.thread)?;
                Ok(local.host.fork(thread, request).await?)
            }
            Self::Remote(remote) => Ok(remote.client.fork(address, &request).await?),
        }
    }

    pub(crate) async fn thread_history(
        &self,
        address: &aj_wire::ThreadAddress,
        agent: AgentId,
        before: u64,
        limit: u64,
    ) -> Result<aj_wire::HistoryPage, ControlError> {
        match self {
            Self::Local(local) => {
                let thread = local
                    .host
                    .checked_thread(&address.session, address.thread)?;
                Ok(local
                    .host
                    .thread_history(thread, agent, before, limit)
                    .await?)
            }
            Self::Remote(remote) => Ok(remote
                .client
                .thread_history(address, agent, before, limit)
                .await?),
        }
    }

    /// One page of `agent`'s history before log position `before` (see
    /// [`aj_wire::HistoryPage`]).
    pub(crate) async fn history(
        &self,
        session: &str,
        agent: AgentId,
        before: u64,
        limit: u64,
    ) -> Result<aj_wire::HistoryPage, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.history(session, agent, before, limit).await?),
            Self::Remote(remote) => {
                Ok(remote.client.history(session, agent, before, limit).await?)
            }
        }
    }

    /// Export the host's complete log, not the client's attached transcript.
    pub(crate) async fn export_html(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<aj_wire::SessionExport, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.export_html_at(session, thread).await?),
            Self::Remote(remote) => Ok(remote.client.export_html(session, thread).await?),
        }
    }

    /// Provider account reports from exactly the host addressed by `session`.
    pub(crate) async fn provider_usage(
        &self,
        session: &str,
    ) -> Result<aj_wire::ProviderUsageReport, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.provider_usage(session).await?),
            Self::Remote(remote) => Ok(remote.client.provider_usage(session).await?),
        }
    }

    /// Execute one confirmed attempt. Retries retain the report target, session
    /// address, and key rather than consulting the current focus or account.
    pub(crate) async fn reset_provider_usage(
        &self,
        session: &str,
        request: &aj_wire::UsageResetRequest,
    ) -> Result<aj_wire::UsageResetResponse, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.reset_provider_usage(session, request).await?),
            Self::Remote(remote) => {
                Ok(remote.client.reset_provider_usage(session, request).await?)
            }
        }
    }

    /// Aggregate facts of the session as the host's store holds it. Like
    /// a page of history, the environment, the accounts and the
    /// export, this read does not open the session.
    pub(crate) async fn session_info(
        &self,
        session: &str,
    ) -> Result<aj_wire::SessionInfo, ControlError> {
        match self {
            Self::Local(local) => Ok(aj_app::session_info::to_wire(
                &local.host.session_info(session).await?,
            )),
            Self::Remote(remote) => Ok(remote.client.session_info(session).await?),
        }
    }

    pub(crate) async fn session_info_at(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<aj_wire::SessionInfo, ControlError> {
        let Some(thread) = thread else {
            return self.session_info(session).await;
        };
        match self {
            Self::Local(local) => Ok(aj_app::session_info::to_wire(
                &local
                    .host
                    .thread_session_info(local.host.checked_thread(session, thread)?)
                    .await?,
            )),
            Self::Remote(remote) => Ok(remote
                .client
                .thread_session_info(&aj_wire::ThreadAddress {
                    session: session.to_owned(),
                    thread,
                })
                .await?),
        }
    }

    /// User-paced prompt history. Local snapshots are coalesced while the UI is
    /// busy, so scanning cannot queue an unbounded number of full lists.
    pub(crate) async fn prompt_history(
        &self,
        session: Option<&str>,
        updates: tokio::sync::watch::Sender<aj_wire::PromptHistory>,
    ) -> Result<aj_wire::PromptHistory, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.prompt_history(session, updates).await?),
            Self::Remote(remote) => Ok(remote
                .client
                .stream_prompt_history(session, updates)
                .await?),
        }
    }

    /// The session environment at the current head. A read: it opens no
    /// session and never moves the head.
    pub(crate) async fn environment(
        &self,
        session: &str,
    ) -> Result<BTreeMap<String, String>, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.environment(session).await?),
            Self::Remote(remote) => Ok(remote.client.environment(session).await?),
        }
    }

    /// Model choices from the addressed host, independent of its config editor.
    pub(crate) async fn models(
        &self,
        session: &str,
    ) -> Result<Vec<aj_models::registry::ModelInfo>, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.models(session).await?),
            Self::Remote(remote) => Ok(remote.client.models(session).await?),
        }
    }

    /// The host's config layers and editor catalogs, as the settings editor
    /// shows them.
    pub(crate) async fn config(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<aj_wire::HostConfig, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.config(session, thread).await?),
            Self::Remote(remote) => Ok(remote.client.config(session, thread).await?),
        }
    }

    /// Write one value into a host config layer, without touching any session.
    pub(crate) async fn edit_config(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        edit: aj_wire::ConfigEdit,
    ) -> Result<(), ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.edit_config(session, thread, edit).await?),
            Self::Remote(remote) => Ok(remote.client.edit_config(session, thread, edit).await?),
        }
    }

    pub(crate) async fn skills(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<Vec<aj_wire::SkillInfo>, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.skills(session, thread).await?),
            Self::Remote(remote) => Ok(remote.client.skills(session, thread).await?),
        }
    }

    pub(crate) async fn toggle_skill(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        toggle: aj_wire::SkillToggle,
    ) -> Result<(), ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.toggle_skill(session, thread, toggle).await?),
            Self::Remote(remote) => Ok(remote.client.toggle_skill(session, thread, toggle).await?),
        }
    }

    /// The host's non-secret account choices for a provider and this session's pin.
    pub(crate) async fn accounts(
        &self,
        session: &str,
        provider: Option<&str>,
    ) -> Result<AccountList, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.accounts(session, provider).await?),
            Self::Remote(remote) => Ok(remote.client.accounts(session, provider).await?),
        }
    }

    /// A bounded byte range of the task's full retained output.
    pub(crate) async fn task_output(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        task: TaskId,
        offset: u64,
    ) -> Result<aj_wire::TaskOutput, ControlError> {
        match self {
            Self::Local(local) => Ok(local
                .host
                .task_output(session, thread, task, offset)
                .await?),
            Self::Remote(remote) => Ok(remote
                .client
                .task_output(session, thread, task, offset)
                .await?),
        }
    }

    pub(crate) async fn environment_at(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<BTreeMap<String, String>, ControlError> {
        let Some(thread) = thread else {
            return self.environment(session).await;
        };
        match self {
            Self::Local(local) => Ok(local
                .host
                .thread_environment(local.host.checked_thread(session, thread)?)
                .await?),
            Self::Remote(remote) => Ok(remote
                .client
                .thread_environment(&aj_wire::ThreadAddress {
                    session: session.to_owned(),
                    thread,
                })
                .await?),
        }
    }

    pub(crate) async fn accounts_at(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        provider: Option<&str>,
    ) -> Result<aj_wire::AccountList, ControlError> {
        let Some(thread) = thread else {
            return self.accounts(session, provider).await;
        };
        match self {
            Self::Local(local) => Ok(local
                .host
                .thread_accounts(local.host.checked_thread(session, thread)?, provider)
                .await?),
            Self::Remote(remote) => Ok(remote
                .client
                .thread_accounts(
                    &aj_wire::ThreadAddress {
                        session: session.to_owned(),
                        thread,
                    },
                    provider,
                )
                .await?),
        }
    }

    /// Resolve within a single directory snapshot. Keep the host-qualified
    /// session address for wire requests, even for an unqualified thread ID.
    pub(crate) async fn resolve_target(
        &self,
        id: &str,
    ) -> anyhow::Result<(String, Option<ThreadId>)> {
        let list = self.sessions().await?;
        resolve_target(&list.sessions, id)
    }

    pub(crate) async fn sessions(&self) -> Result<SessionList, ControlError> {
        match self {
            Self::Local(local) => Ok(local.host.sessions().await?),
            Self::Remote(remote) => Ok(remote.client.sessions().await?),
        }
    }

    /// Read the previews of `ids`, the sessions a browser is showing. Batches
    /// arrive independently, errors do not discard healthy rows, and receiver
    /// closure cancels work.
    pub(crate) async fn session_previews(
        &self,
        ids: Vec<String>,
        tx: tokio::sync::mpsc::UnboundedSender<Result<Vec<aj_wire::SessionPreview>, ControlError>>,
    ) {
        // Batches start in the order given so the first rows fill first. A few
        // in flight let healthy hosts make progress beside a slow one.
        let batches: Vec<Vec<String>> = ids.chunks(PREVIEW_BATCH).map(<[String]>::to_vec).collect();
        let mut reads = futures::stream::iter(batches)
            .map(|batch| async move {
                match self {
                    Self::Local(local) => local
                        .host
                        .session_previews_for(&batch)
                        .await
                        .map(|previews| {
                            (
                                previews
                                    .iter()
                                    .map(aj_app::session_preview::to_wire)
                                    .collect(),
                                Vec::new(),
                            )
                        })
                        .map_err(ControlError::from),
                    Self::Remote(remote) => remote
                        .client
                        .session_previews(&batch)
                        .await
                        .map(|answer| (answer.previews, answer.incomplete))
                        .map_err(ControlError::from),
                }
            })
            .buffer_unordered(4);
        let mut reported = std::collections::HashSet::new();
        loop {
            let next = tokio::select! {
                biased;
                _ = tx.closed() => return,
                next = reads.next() => next,
            };
            let Some(result) = next else {
                break;
            };
            let sent = match result {
                Ok((previews, incomplete)) => {
                    let mut sent = tx.send(Ok(previews));
                    for failure in incomplete {
                        if sent.is_ok() && reported.insert(failure.host.clone()) {
                            sent = tx.send(Err(ControlError::Preview(format!(
                                "previews from {}: {}",
                                failure.host, failure.message
                            ))));
                        }
                    }
                    sent
                }
                Err(err) => {
                    // A refusal applies to the remaining batches too. Dropping
                    // the stream cancels every in-flight request future.
                    let message = if err.unknown_endpoint() {
                        "This host is too old for session previews. Update it.".to_string()
                    } else {
                        format!("previews: {err}")
                    };
                    let _ = tx.send(Err(ControlError::Preview(message)));
                    return;
                }
            };
            if sent.is_err() {
                return;
            }
        }
    }

    /// Create a session with the creator's settings, an optional first prompt
    /// and an optional tag, answering its id. Per-session settings follow
    /// whoever creates the session.
    ///
    /// `host` names which of the peer's hosts the session is for. `None` leaves
    /// that to the peer, which is what an absent host field means on the wire:
    /// the one working directory a plain host serves, or the sole host of a
    /// gateway that has one. A gateway with a choice to make refuses rather
    /// than guessing, so a caller with a user to ask asks first.
    ///
    /// `tag` is expected to have been normalized already, which is what lets
    /// the local and the remote arm hand it on unchanged.
    ///
    /// A create whose session exists but whose tag or first prompt did not
    /// land answers [`ControlError::PartialCreate`], which carries the id: it
    /// is not a create that failed, and a caller that treats it as one
    /// strands the session it just made.
    pub(crate) async fn create(
        &self,
        host: Option<String>,
        settings: Option<SessionSettings>,
        prompt: Option<Vec<UserContent>>,
        tag: Option<String>,
        session_env: Option<BTreeMap<String, String>>,
    ) -> Result<String, ControlError> {
        match self {
            Self::Local(local) => {
                local.host.creates_here(host.as_deref())?;
                Ok(local
                    .host
                    .create_with(settings, prompt, tag, session_env)
                    .await?)
            }
            Self::Remote(remote) => {
                let created = remote
                    .client
                    .create_session(CreateSessionRequest {
                        host,
                        settings,
                        prompt: prompt.map(|content| PromptInput::Content { content }),
                        tag,
                        env: session_env,
                    })
                    .await?;
                match created.incomplete {
                    None => Ok(created.id),
                    Some(message) => Err(ControlError::PartialCreate {
                        session: created.id,
                        message,
                    }),
                }
            }
        }
    }

    /// Open one frame stream covering every session in `requests`, each
    /// offering its own cursor.
    ///
    /// One stream per client, not one per session: the ordering guarantees are
    /// per stream, and changing the attach set means reopening it.
    /// A failure of the request itself leaves the caller with the stream it
    /// already had. What becomes of each named session arrives on the stream:
    /// its attach block, whose opening `state` says it is one, or an `error`.
    pub(crate) async fn attach_all(
        &self,
        requests: &[AttachRequest],
    ) -> Result<Stream, ControlError> {
        match self {
            Self::Local(local) => Ok(Stream::Local(local.host.attach(requests).await?)),
            Self::Remote(remote) => Ok(Stream::Remote {
                events: remote.client.events(requests).await?,
                lost: None,
            }),
        }
    }
}

/// Translate a host command into the wire request that carries it (spec
/// 6.6).
///
/// A model change travels as the `(api, url, name)` triple rather than as a
/// catalog object: the host resolves it against its own catalog and
/// credentials, so a client never hands a peer a model row it made up.
fn wire_command(command: Command) -> RemoteCommand {
    match command {
        Command::Goal(request) => RemoteCommand::Goal(request),
        Command::Prompt { agent, content } => RemoteCommand::Prompt(PromptRequest {
            agent: agent_target(agent),
            input: PromptInput::Content { content },
        }),
        Command::Steer { agent, text } => RemoteCommand::Steer(SteerRequest {
            text,
            agent: agent_target(agent),
        }),
        Command::Cancel { agent } => RemoteCommand::Cancel(CancelRequest {
            agent: agent_target(agent),
        }),
        Command::Queue(QueueOp::Remove { agent }) => RemoteCommand::Queue(QueueRequest {
            op: QueueOperation::Remove,
            agent: agent_target(agent),
        }),
        Command::Queue(QueueOp::Clear) => RemoteCommand::Queue(QueueRequest {
            op: QueueOperation::Clear,
            agent: None,
        }),
        Command::Compact { instructions } => {
            RemoteCommand::Compact(CompactRequest { instructions })
        }
        Command::Env { key, value } => RemoteCommand::Env(EnvRequest { key, value }),
        Command::Account { provider, account } => {
            RemoteCommand::Account(AccountRequest { provider, account })
        }
        Command::Settings(change) => RemoteCommand::Settings(settings_request(change)),
        // A cleared tag travels as the empty string, which is what the route
        // reads as "clear".
        Command::Tag { tag } => RemoteCommand::Tag(TagRequest {
            tag: tag.unwrap_or_default(),
        }),
        Command::Archive { archived } => RemoteCommand::Archive(ArchiveRequest { archived }),
        Command::KillAgent { agent } => RemoteCommand::KillAgent(KillAgentRequest { agent }),
        Command::KillTask { task } => RemoteCommand::KillTask(task),
        Command::Continue => RemoteCommand::Continue,
    }
}

/// The wire form of a host settings change, including its persistence intent.
pub(crate) fn settings_request(change: SettingsChange) -> SettingsRequest {
    let SettingsChange {
        agent,
        axis,
        persist,
    } = change;
    let mut wire = SessionSettings::default();
    match axis {
        SettingsAxis::OracleModel(info) => {
            wire.oracle_model = Some(ModelSelection {
                api: info.provider,
                name: info.id,
                url: None,
            })
        }
        SettingsAxis::OracleThinking(level) => {
            wire.oracle_thinking = Some(thinking_config_name(level.as_ref()).to_string())
        }
        SettingsAxis::OracleVerbosity(verbosity) => {
            wire.oracle_verbosity = Some(
                verbosity_name(verbosity.map(aj_app::model::config_verbosity_to_unified))
                    .to_string(),
            )
        }
        SettingsAxis::Model(info) => {
            // The triple, never the catalog row: the host resolves
            // `(api, name)` against its own catalog and credentials. The url
            // slot stays empty because it is an *override*, and echoing this
            // client's catalog default back would silently repoint the host at
            // whatever endpoint our own `models.json` happens to name. An
            // explicit endpoint override belongs to the session's creator and
            // rides the create request instead.
            wire.model = Some(ModelSelection {
                api: info.provider.clone(),
                url: None,
                name: info.id.clone(),
            });
        }
        SettingsAxis::Thinking(level) => {
            // The wire vocabulary is the log's and the `state` frame's, so the
            // level travels by its canonical name and the host validates it
            // against the model it actually holds.
            wire.thinking = Some(thinking_config_name(level.as_ref()).to_string());
        }
        SettingsAxis::ThinkingDisplay(display) => {
            wire.thinking_display = Some(thinking_display_name(display).to_string());
        }
        SettingsAxis::Speed(speed) => wire.speed = Some(speed_name(speed.as_ref()).to_string()),
        SettingsAxis::Verbosity(verbosity) => {
            let unified = verbosity.map(aj_app::model::config_verbosity_to_unified);
            wire.verbosity = Some(verbosity_name(unified).to_string());
        }
    }
    SettingsRequest {
        persist,
        agent: agent_target(agent),
        change: wire,
    }
}

/// The wire's agent target: absent for the main agent, which is the default
/// every request omits.
fn agent_target(agent: AgentId) -> Option<AgentId> {
    match agent {
        AgentId::Main => None,
        AgentId::Sub(_) => Some(agent),
    }
}

/// One session's frame stream, whichever transport carries it.
pub(crate) enum Stream {
    Local(Attachment),
    Remote {
        events: RemoteEvents,
        /// A failure `try_recv` saw. The next [`Stream::recv`] reports it, so
        /// a drain never swallows a lost stream.
        lost: Option<RemoteError>,
    },
}

/// What a receive step yielded.
pub(crate) enum ControlFrame {
    Frame(Frame),
    /// The stream failed and the client owes a re-attach.
    Lost(ControlError),
    /// The stream ended with no failure behind it.
    ///
    /// What an in-process stream reports for every loss, since the host does
    /// not word them: the host going away, and reliable-frame overflow
    /// evicting a shell that stopped draining. The re-attach tells
    /// those apart, because a host that is gone refuses it.
    Closed,
}

impl Stream {
    /// The next frame, awaiting one.
    pub(crate) async fn recv(&mut self) -> ControlFrame {
        match self {
            Self::Local(attachment) => match attachment.recv().await {
                Some(frame) => ControlFrame::Frame(frame),
                None => ControlFrame::Closed,
            },
            Self::Remote { events, lost, .. } => {
                if let Some(err) = lost.take() {
                    return ControlFrame::Lost(err.into());
                }
                match events.recv().await {
                    Some(Ok(frame)) => ControlFrame::Frame(frame),
                    Some(Err(err)) => ControlFrame::Lost(err.into()),
                    // A remote stream that ends cleanly is still a connection
                    // this client no longer has, and the recovery is the same
                    // re-attach, so it is reported as a loss rather than as a
                    // shutdown.
                    None => ControlFrame::Lost(
                        RemoteError::Stream("the host closed it".to_string()).into(),
                    ),
                }
            }
        }
    }

    /// The next frame if one is already buffered, for the drive loop's
    /// per-iteration drain.
    ///
    /// A failure is not returned here: it is held for the next [`Self::recv`],
    /// which is the one place the loop reacts to a lost stream.
    pub(crate) fn try_recv(&mut self) -> Option<Frame> {
        match self {
            Self::Local(attachment) => attachment.try_recv(),
            Self::Remote { events, lost, .. } => {
                if lost.is_some() {
                    return None;
                }
                // `now_or_never` is the try-form of the stream: polling the
                // event source once either yields a decoded frame or leaves it
                // exactly where it was. Nothing is buffered inside the dropped
                // future, so no frame can be lost this way.
                match events.recv().now_or_never() {
                    Some(Some(Ok(frame))) => Some(frame),
                    Some(Some(Err(err))) => {
                        *lost = Some(err);
                        None
                    }
                    Some(None) => {
                        *lost = Some(RemoteError::Stream("the host closed it".to_string()));
                        None
                    }
                    None => None,
                }
            }
        }
    }

    /// Mark a remote stream as failed, the state a transport error leaves it
    /// in, so a test can model a dropped connection without a real network
    /// fault. A local stream has no such state and is left alone.
    #[cfg(test)]
    pub(crate) fn cut(&mut self) {
        if let Self::Remote { lost, .. } = self {
            *lost = Some(RemoteError::Stream("the connection was cut".to_string()));
        }
    }
}

#[cfg(test)]
pub(crate) mod history_tests {
    use super::*;
    use crate::remote::tests::{
        HostHandles, addr, bounded, history_updates, host_setup, scripted, snapshot,
    };
    use crate::remote::{IdentityGate, RemoteServer};
    use std::time::Duration;

    /// Store a session `name` holding `prompts`, each with its time in
    /// milliseconds, by importing a JSONL file that is left beside it.
    /// Return the stored UUID, not the legacy file stem.
    pub(crate) fn write_prompts(
        persistence: &aj_session::ProjectSessions,
        name: &str,
        prompts: &[(&str, i64)],
    ) -> String {
        use std::io::Write;
        let dir = persistence.sessions_dir();
        std::fs::create_dir_all(dir).unwrap();
        let mut file = std::fs::File::create(dir.join(format!("{name}.jsonl"))).unwrap();
        for (i, (text, time)) in prompts.iter().enumerate() {
            writeln!(
                file,
                "{}",
                serde_json::json!({
                    "id": i.to_string(), "thread": "user", "type": "message",
                    "parent_id": i.checked_sub(1).map(|parent| parent.to_string()),
                    "timestamp": chrono::DateTime::from_timestamp_millis(*time).unwrap(),
                    "message": { "role": "user", "timestamp": time,
                        "content": [{"type": "text", "text": text}] }
                })
            )
            .unwrap();
        }
        drop(file);
        persistence
            .migrate_jsonl_with_id(name)
            .unwrap()
            .1
            .expect("fresh import")
    }

    #[tokio::test]
    async fn prompt_history_adapters_scope_rank_dedup_and_cap_without_materializing() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("sessions");
        let other = dir.path().join("other-workspace");
        let persistence = aj_session::ProjectSessions::for_project(
            dir.path().join("sessions.sqlite3"),
            store.clone(),
            "sessions".into(),
        );
        let other_persistence = aj_session::ProjectSessions::for_project(
            persistence.sqlite_path(),
            other.clone(),
            "other-workspace".into(),
        );
        // The newest prompt lives in the oldest-named session. Traversal-order
        // truncation or selecting a duplicate's first occurrence loses it.
        let text = format!("{}\nsearch-tail", "full prompt ".repeat(200));
        let first = write_prompts(&persistence, "a", &[(&text, 9000), (" shared ", 8000)]);
        write_prompts(&persistence, "z", &[("shared", 1), ("workspace-only", 2)]);
        let bulk = (0..2100).map(|i| format!("other-{i}")).collect::<Vec<_>>();
        let mut prompts = bulk.iter().map(|s| (s.as_str(), 3)).collect::<Vec<_>>();
        prompts.push(("shared", 10000));
        write_prompts(&other_persistence, "z", &prompts);
        // A session file that was never imported contributes nothing, and
        // neither does a stale source or an intermediate database.
        std::fs::write(
            store.join("unimported.jsonl"),
            std::fs::read(store.join("z.jsonl")).unwrap(),
        )
        .unwrap();
        std::fs::write(store.join("a.jsonl"), b"stale source\n").unwrap();
        std::fs::write(other.join("z.jsonl"), b"stale source\n").unwrap();
        std::fs::write(store.join("sessions.sqlite3"), b"ignored intermediate").unwrap();
        let mut setup = host_setup(
            &dir,
            snapshot(scripted(vec![], 0, Duration::ZERO)),
            HostHandles::new(&dir),
            None,
        );
        setup.persistence = persistence.clone();
        let host = aj_app::host::SessionHost::new(setup).unwrap();
        let server = RemoteServer::bind(host.clone(), addr("127.0.0.1:0"), IdentityGate::local())
            .await
            .unwrap();
        let client = RemoteClient::new(&server.url()).unwrap();
        let local = Control::local(host.clone());
        let remote = Control::remote(client);
        for session in [Some(first.as_str()), None] {
            let left = bounded(
                "local history",
                local.prompt_history(session, history_updates()),
            )
            .await
            .unwrap();
            let right = bounded(
                "HTTP history",
                remote.prompt_history(session, history_updates()),
            )
            .await
            .unwrap();
            assert_eq!(left, right);
            assert!(right.incomplete.is_empty());
            if session.is_some() {
                assert_eq!(
                    right
                        .prompts
                        .iter()
                        .map(|p| p.text.as_str())
                        .collect::<Vec<_>>(),
                    [&text, "shared", "workspace-only"]
                );
                assert!(right.prompts.iter().all(|p| p.project.is_none()));
            } else {
                assert_eq!(right.prompts.len(), aj_wire::PROMPT_HISTORY_LIMIT);
                assert_eq!(right.prompts[0].text, "shared");
                assert_eq!(right.prompts[0].project.as_deref(), Some("other-workspace"));
                assert_eq!(right.prompts[1].text, text);
                assert_eq!(
                    right.prompts.iter().filter(|p| p.text == "shared").count(),
                    1
                );
            }
        }
        assert!(
            host.sessions()
                .await
                .unwrap()
                .sessions
                .iter()
                .all(|row| !row.live)
        );
        assert!(
            local
                .prompt_history(Some("missing"), history_updates())
                .await
                .is_err()
        );
        assert!(
            remote
                .prompt_history(Some("missing"), history_updates())
                .await
                .is_err()
        );
        host.shutdown().await;
        server.shutdown().await;
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    use crate::remote::tests::{HostHandles, addr, bounded, scripted, scripted_host};
    use crate::remote::{IdentityGate, RemoteServer};
    use std::time::Duration;

    async fn collect(control: &Control, ids: &[String]) -> Vec<aj_wire::SessionPreview> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bounded("preview scan", control.session_previews(ids.to_vec(), tx)).await;
        let mut rows = Vec::new();
        while let Some(batch) = rx.recv().await {
            rows.extend(batch.expect("preview batch"));
        }
        rows.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        rows
    }

    #[tokio::test]
    async fn preview_adapters_read_archived_and_locked_cold_logs_without_materializing() {
        use aj_agent::message::AgentMessage;
        use aj_models::types::{Message, UserMessage};
        use aj_session::log::LogEntryKind;
        use aj_session::{ProjectSessions, SessionLock, SessionLog};

        let dir = tempfile::tempdir().expect("tempdir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let text = format!("{} search-tail", "long prompt ".repeat(1000));
        let mut log = SessionLog::create(&persistence).expect("log");
        let id = log.session_id().to_string();
        log.append(
            AgentId::Main,
            LogEntryKind::Message {
                message: AgentMessage::wire(Message::User(UserMessage::text(&text))),
            },
        )
        .expect("message");
        drop(log);
        persistence.write_tag(&id, Some("label")).expect("tag");
        persistence.write_archived(&id, true).expect("archive");
        let _lock = SessionLock::try_acquire(&persistence, &id, "other-writer")
            .expect("lock")
            .expect("not held");
        // Legacy files are invisible to host and client.
        let empty = persistence
            .sessions_dir()
            .join("2000-01-01-00-00-00-000.jsonl");
        std::fs::write(empty, b"").expect("empty log file");
        let host = scripted_host(
            &dir,
            scripted(vec![], 0, Duration::ZERO),
            HostHandles::new(&dir),
            None,
        );
        let server = RemoteServer::bind(host.clone(), addr("127.0.0.1:0"), IdentityGate::local())
            .await
            .expect("server");
        let client = RemoteClient::new(&server.url()).expect("client");
        let before = host.sessions().await.expect("directory");
        assert_eq!(before.sessions.len(), 1);
        assert!(before.sessions.iter().all(|row| !row.live));
        assert!(SessionLock::is_held(&persistence, &id).expect("rival holds the session"));
        let ids: Vec<String> = before.sessions.iter().map(|row| row.id.clone()).collect();
        let local = collect(&Control::local(host.clone()), &ids).await;
        let remote = collect(&Control::remote(client.clone()), &ids).await;
        assert_eq!(local, remote);
        assert_eq!(remote.len(), 1);
        let row = remote
            .iter()
            .find(|row| row.session_id == id)
            .expect("preview");
        assert_eq!(row.first_user_message.as_deref(), Some(text.as_str()));
        assert_eq!(row.message_count, 1);
        assert_eq!(row.tag.as_deref(), Some("label"));
        assert!(row.archived);
        assert!(
            host.sessions()
                .await
                .expect("directory")
                .sessions
                .iter()
                .all(|row| !row.live)
        );
        // Ids the store does not have, or could never hold, are left out of a
        // batch rather than refusing the rows beside them.
        let answer = client
            .session_previews(&["absent".to_string(), "bad/id".to_string(), id.clone()])
            .await
            .expect("batch");
        assert_eq!(answer.previews.len(), 1);
        assert_eq!(answer.previews[0].session_id, id);
        assert!(answer.incomplete.is_empty());
        host.shutdown().await;
        server.shutdown().await;
    }

    fn preview_json(id: &str) -> serde_json::Value {
        serde_json::json!({
            "session_id": id, "modified": "2026-01-01T00:00:00Z",
            "created_at": "2026-01-01T00:00:00Z", "last_message_at": "2026-01-01T00:00:00Z",
            "message_count": 0, "first_user_message": null,
            "tag": null, "archived": false
        })
    }

    fn requested(params: &[(String, String)]) -> Vec<String> {
        params
            .iter()
            .filter(|(key, _)| key == "session")
            .map(|(_, id)| id.clone())
            .collect()
    }

    /// A batch that has answered reaches the browser while a later batch is
    /// still being read, and closing the browser stops the remaining reads.
    #[tokio::test]
    async fn preview_remote_emits_ready_batches_and_cancels_abandoned_reads() {
        use axum::{Json, Router, extract::Query, routing::get};
        let ids: Vec<String> = (0..PREVIEW_BATCH * 2).map(|i| format!("s{i:02}")).collect();
        let (started, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route(
            "/v1/previews",
            get(move |Query(params): Query<Vec<(String, String)>>| {
                let started = started.clone();
                async move {
                    let batch = requested(&params);
                    let _ = started.send(batch.clone());
                    // The second batch never answers.
                    if batch.first().map(String::as_str) != Some("s00") {
                        futures::future::pending::<()>().await;
                    }
                    Json(serde_json::json!({
                        "previews": batch.iter().map(|id| preview_json(id)).collect::<Vec<_>>(),
                        "incomplete": [],
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind(addr("127.0.0.1:0"))
            .await
            .expect("bind");
        let control = Control::remote(
            RemoteClient::new(&format!("http://{}", listener.local_addr().expect("addr")))
                .expect("client"),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let scan = tokio::spawn(async move {
            control.session_previews(ids, tx).await;
        });
        let rows = bounded("first batch before the slow one completes", rx.recv())
            .await
            .expect("batch")
            .expect("previews");
        assert_eq!(rows.len(), PREVIEW_BATCH);
        assert_eq!(rows[0].session_id, "s00");
        let mut started = Vec::new();
        for _ in 0..2 {
            started.push(
                bounded("in-flight request", requests.recv())
                    .await
                    .expect("request"),
            );
        }
        assert!(started.iter().all(|batch| batch.len() == PREVIEW_BATCH));
        drop(rx);
        bounded("abandoned scan stops", scan)
            .await
            .expect("scan task");
        server.abort();
        let _ = server.await;
    }

    /// Through a gateway a batch answers for the hosts it could read and names
    /// the ones it could not. The client keeps the rows, reports each failing
    /// host once, and treats a host that lacks the endpoint as a refusal.
    #[tokio::test]
    async fn preview_remote_keeps_partial_batches_and_reports_each_host_once() {
        use axum::{Json, Router, extract::Query, response::IntoResponse, routing::get};
        let ids: Vec<String> = (0..PREVIEW_BATCH + 1)
            .map(|i| {
                let host = if i % 2 == 0 { "good" } else { "old" };
                format!("{host}/{i:02}")
            })
            .collect();
        let app = Router::new().route(
                "/v1/previews",
                get(|Query(params): Query<Vec<(String, String)>>| async move {
                    let batch = requested(&params);
                    let previews: Vec<_> = batch
                        .iter()
                        .filter(|id| id.starts_with("good"))
                        // One good row is gone from the store.
                        .filter(|id| !id.ends_with("/00"))
                        .map(|id| preview_json(id))
                        .collect();
                    Json(serde_json::json!({
                        "previews": previews,
                        "incomplete": [{"host": "old", "message": "This host is too old for session previews. Update it."}],
                    }))
                    .into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind(addr("127.0.0.1:0"))
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let control = Control::remote(RemoteClient::new(&base).expect("client"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bounded("scan", control.session_previews(ids.clone(), tx)).await;
        let mut rows = Vec::new();
        let mut errors = Vec::new();
        while let Some(batch) = rx.recv().await {
            match batch {
                Ok(batch) => rows.extend(batch),
                Err(err) => errors.push(err.to_string()),
            }
        }
        assert_eq!(rows.len(), (PREVIEW_BATCH + 1).div_ceil(2) - 1, "{rows:?}");
        assert!(rows.iter().all(|row| row.session_id.starts_with("good/")));
        assert_eq!(
            errors.len(),
            1,
            "two batches, one host named once: {errors:?}"
        );
        assert!(
            errors[0].contains("previews from old")
                && errors[0].contains("too old for session previews")
        );

        // A peer without the endpoint at all is one refusal, not one per batch.
        let control =
            Control::remote(RemoteClient::new(&format!("{base}/nowhere")).expect("client"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bounded("scan", control.session_previews(ids, tx)).await;
        let mut errors = Vec::new();
        while let Some(batch) = rx.recv().await {
            errors.push(
                batch
                    .expect_err("no rows from a missing endpoint")
                    .to_string(),
            );
        }
        assert_eq!(errors.len(), 1, "{errors:?}");
        server.abort();
        let _ = server.await;
    }
}

#[cfg(test)]
mod credential_tests;

#[cfg(test)]
mod context_tests;

#[cfg(test)]
mod task_output_tests;

#[cfg(test)]
#[path = "control/branch_tests.rs"]
mod branch_tests;
#[cfg(test)]
mod goal_tests;
