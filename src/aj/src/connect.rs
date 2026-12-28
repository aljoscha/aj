//! `aj connect <url>`: the client half of connect mode.
//!
//! Everything here runs before a terminal is taken over, so an unreachable
//! host or a protocol mismatch is a plain CLI error rather than a notice
//! nobody sees. What it produces is the [`Control`] the shell drives, the
//! session it opens with, and the host facts the chrome needs.
//!
//! Session selection follows the connect-mode rule below, and the command line has already been
//! read into the three states it has (`aj_app::cli::args::ConnectSession`): a
//! session named, one this run creates, or the host's own choice. A create
//! carries the settings this client's user actually stated, because
//! per-session settings follow whoever creates the session,
//! and the host `--host` named when the peer serves more than one.

use std::path::PathBuf;

use aj_app::cli::args::{Args, ConnectLaunch, ConnectSession};
use aj_conf::{Config, ConfigLayer};
use aj_models::{speed_name, thinking_config_name, verbosity_name};
use aj_wire::{DirectoryHost, Hello, ModelSelection, SessionSettings};
use anyhow::{Context, Result, anyhow};

use crate::control::{Control, ControlError};
use crate::host_picker::resolve_host;
use crate::remote::RemoteClient;

/// A connected client: the control surface, the focused session, and what the
/// handshake said about the host.
pub(crate) struct Connected {
    pub(crate) control: Control,
    pub(crate) session: String,
    pub(crate) thread: Option<aj_session::ThreadId>,
    /// The endpoint's working directory. Present for a direct host and absent
    /// for a gateway, whose selected host's directory arrives in its directory
    /// rows instead.
    pub(crate) working_directory: Option<PathBuf>,
    /// Safe display name for a direct host. Gateway names come from directory rows.
    pub(crate) host_label: Option<String>,
    /// Whether the session was created by this connect, which is what decides
    /// if it gets a fresh session's notices.
    pub(crate) created: bool,
}

/// Dial what `launch` asks for, settle version skew, and resolve the session
/// to open.
///
/// Taking the whole launch rather than its parts is what keeps the run that is
/// dialled the run the command line asked for: a caller outside `aj_app` has no
/// way to assemble one that says something else.
///
/// The launch prompt is not submitted here: the caller submits it through the
/// ordinary prompt path once the shell is attached, exactly as a local run
/// does, so a created and a resumed session behave the same way.
pub(crate) async fn connect(
    args: &Args,
    config: &Config,
    stated: &Stated,
    launch: &ConnectLaunch<'_>,
) -> Result<Connected> {
    let client = RemoteClient::new(launch.url())
        .with_context(|| format!("could not use {:?} as a control-port URL", launch.url()))?;
    let hello: Hello = client
        .hello()
        .await
        .with_context(|| format!("could not reach an aj host at {}", client.base()))?;
    let working_directory = hello.working_directory.clone();
    let control = Control::remote(client);
    let settings = creator_settings(args, config, stated);
    // Refused here rather than on the host: a create the host would reject
    // for its label is a round trip that reports after the terminal is gone,
    // and the flag is this client's own input to validate.
    let tag = args.launch_tag().map_err(|err| anyhow!("--tag: {err}"))?;
    let session_env = args.launch_env().map_err(|err| anyhow!("--env: {err}"))?;
    let host = match launch.host() {
        Some(named) => resolve_named_host(&control, &hello, named).await?,
        None => None,
    };
    let (session, thread, created) =
        resolve_session(&control, launch.session(), host, settings, tag, session_env).await?;
    Ok(Connected {
        control,
        session,
        thread,
        host_label: working_directory.as_ref().and_then(|_| {
            crate::sidebar::host_label(&DirectoryHost {
                id: Some(hello.host_id),
                name: hello.name,
                address: None,
                working_directory: None,
                unreachable: false,
            })
            .map(str::to_string)
        }),
        working_directory,
        created,
    })
}

/// The full id of the host `--host` named, refused before the terminal is
/// taken over.
///
/// A plain host is its own single candidate, named by the id it introduced
/// itself with, which is also the only value its create route accepts. It is
/// recognized by the working directory a gateway reports none of,
/// and answered from the handshake alone: a directory read is an enumeration of
/// the host's whole store, and there is nothing in it this needs.
///
/// A gateway's candidates are the hosts it publishes. `None` when it
/// publishes none, because then there is nowhere to create at all and the
/// gateway's own refusal says so better than one invented here.
async fn resolve_named_host(
    control: &Control,
    hello: &Hello,
    named: &str,
) -> Result<Option<String>> {
    let hosts = match &hello.working_directory {
        Some(_) => vec![DirectoryHost {
            id: Some(hello.host_id.clone()),
            address: None,
            // The host named itself in this handshake, and this row stands in
            // for what a gateway would have published about it.
            name: hello.name.clone(),
            working_directory: hello.working_directory.clone(),
            unreachable: false,
        }],
        None => {
            control
                .sessions()
                .await
                .context("could not read the host's session list")?
                .hosts
        }
    };
    if hosts.is_empty() {
        return Ok(None);
    }
    resolve_host(&hosts, named)
        .map(Some)
        .map_err(|err| anyhow!("--host: {err}"))
}

/// Resolve the session to attach, creating one when that is what the
/// selection rule says.
///
/// The default attach passes over archived rows and fails when no candidate
/// exists. Only an explicit new-session request creates. An explicit id in
/// the host's directory is answered whatever its bit says: archiving puts a
/// session away, it does not close it.
async fn resolve_session(
    control: &Control,
    session: ConnectSession<'_>,
    host: Option<String>,
    settings: Option<SessionSettings>,
    tag: Option<String>,
    session_env: Option<std::collections::BTreeMap<String, String>>,
) -> Result<(String, Option<aj_session::ThreadId>, bool)> {
    match session {
        ConnectSession::Named(id) => {
            let (session, thread) = control.resolve_target(id).await?;
            Ok((session, thread, false))
        }
        ConnectSession::Fresh => Ok((
            create(control, host, settings, tag, session_env).await?,
            None,
            true,
        )),
        ConnectSession::Latest => {
            let list = control
                .sessions()
                .await
                .context("could not read the host's session list")?;
            // Most recently modified, with the id as the tie-break: ids are
            // minted as timestamps, so the higher one is the younger session.
            // Only an explicit address can select an archived session
            // or one outside its host's startup project.
            let latest = list
                .sessions
                .iter()
                .filter(|summary| !summary.other_project && !summary.archived)
                .max_by_key(|summary| (summary.last_activity, summary.id.clone()))
                .map(|summary| summary.id.clone());
            latest.map(|session| (session, None, false)).ok_or_else(|| {
                anyhow!(
                    "no sessions to resume; use `aj connect <url> --new` to start a new session"
                )
            })
        }
    }
}

/// Create the session connect mode opens with.
///
/// A create whose session exists but whose label did not land is not a
/// failed create: connect attaches the session it just made and says what
/// did not stick. Failing here instead would leave a session on the host
/// that nobody asked for and nobody is looking at.
async fn create(
    control: &Control,
    host: Option<String>,
    settings: Option<SessionSettings>,
    tag: Option<String>,
    session_env: Option<std::collections::BTreeMap<String, String>>,
) -> Result<String> {
    match control.create(host, settings, None, tag, session_env).await {
        Ok(session) => Ok(session),
        Err(ControlError::PartialCreate { session, message }) => {
            eprintln!("aj: warning: {message}");
            Ok(session)
        }
        // A peer serving several hosts will not guess which one a create is
        // for, and a run with no terminal cannot be asked, so the refusal
        // names the flag that answers it.
        Err(err) if err.ambiguous_host() => {
            Err(err).context("could not create a session: name the host it is for with --host <id>")
        }
        Err(err) => Err(err).context("could not create a session"),
    }
}

/// Which settings a human actually stated, as opposed to what a config
/// resolves to when nobody said anything.
///
/// Provenance is the line that decides what travels with a create,
/// and it is only readable from the config *layers*: the effective [`Config`]
/// a process runs with has the built-in fallbacks baked into the same `Option`
/// fields, so a written `thinking = "xhigh"` and an absent one look identical
/// there.
pub(crate) struct Stated {
    user: ConfigLayer,
    project: ConfigLayer,
}

impl Stated {
    pub(crate) fn new(user: ConfigLayer, project: ConfigLayer) -> Self {
        Self { user, project }
    }

    /// Whether either layer writes `key`. Which layer wins does not matter
    /// here, only that some file says something.
    fn has(&self, key: &str) -> bool {
        self.user.is_set(key) || self.project.is_set(key)
    }
}

/// The settings this client *stated*, for a session it creates, or `None`
/// when it stated nothing.
///
/// The line is drawn at provenance rather than at value: an axis
/// travels only when a human named it, through a CLI flag, an environment
/// variable, or an entry written in this client's config. The built-in
/// fallback a config resolves to when nothing is written is not a preference,
/// and sending it would ask the host to honor an opinion nobody holds, which a
/// host serving a narrow-vocabulary model would rightly refuse. What we omit
/// the host defaults itself, against the model it actually runs.
fn creator_settings(args: &Args, config: &Config, stated: &Stated) -> Option<SessionSettings> {
    let selection = aj_app::model::ModelSelection::merge(args, config);
    let model_stated = args.model_api.is_some()
        || args.model_name.is_some()
        || args.model_url.is_some()
        || ["model_api", "model_name", "model_url"]
            .iter()
            .any(|key| stated.has(key));
    let model = selection
        .api
        .zip(selection.name)
        .filter(|_| model_stated)
        .map(|(api, name)| ModelSelection {
            api,
            name,
            url: selection.url,
        });
    let oracle_model = config
        .oracle_model_api
        .as_ref()
        .zip(config.oracle_model_name.as_ref())
        .filter(|_| {
            ["oracle_model_api", "oracle_model_name", "oracle_model_url"]
                .iter()
                .any(|key| stated.has(key))
        })
        .map(|(api, name)| ModelSelection {
            api: api.clone(),
            name: name.clone(),
            url: config.oracle_model_url.clone(),
        });
    let speed = args
        .speed
        .as_deref()
        .and_then(|name| name.parse::<aj_conf::ConfigSpeed>().ok())
        .or_else(|| config.speed.clone())
        .and_then(|value| aj_models::speed_from_name(&value.to_string()))
        .flatten();
    let thinking = args.thinking.or(config.thinking);
    let settings = SessionSettings {
        model,
        account: args.account_selection(),
        oracle_model,
        oracle_thinking: stated.has("oracle_thinking").then(|| {
            thinking_config_name(
                aj_app::model::default_thinking_from_config(config.oracle_thinking).as_ref(),
            )
            .to_string()
        }),
        oracle_verbosity: stated.has("oracle_verbosity").then(|| {
            config
                .oracle_verbosity
                .map(|v| v.to_string())
                .unwrap_or_else(|| "default".into())
        }),
        // The effective config carries the value, the layers carry whether
        // anyone asked for it, so both are consulted per axis.
        thinking: (args.thinking.is_some() || stated.has("thinking")).then(|| {
            let level = aj_app::model::default_thinking_from_config(thinking);
            thinking_config_name(level.as_ref()).to_string()
        }),
        thinking_display: stated.has("thinking_display").then(|| {
            aj_app::session_setup::thinking_display_name(config.thinking_display).to_string()
        }),
        speed: (args.speed.is_some() || stated.has("speed"))
            .then(|| speed_name(speed.as_ref()).to_string()),
        verbosity: stated.has("verbosity").then(|| {
            let unified = config
                .verbosity
                .map(aj_app::model::config_verbosity_to_unified);
            verbosity_name(unified).to_string()
        }),
    };
    (settings != SessionSettings::default()).then_some(settings)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use aj_app::host::{Command, SessionHost};
    use aj_wire::SessionSummary;
    use tempfile::TempDir;

    use super::*;
    use crate::remote::tests::{
        HostHandles, addr, bounded, counted_protocol_peer, scripted, scripted_host,
    };
    use crate::remote::{IdentityGate, RemoteServer};

    fn args(argv: &[&str]) -> Args {
        Args::try_parse_from(argv).expect("args parse")
    }

    /// A layer that writes `keys`, standing in for a config file that does.
    /// The values only have to parse: statedness is what is under test.
    fn wrote(keys: &[(&str, &str)]) -> ConfigLayer {
        let mut layer = ConfigLayer::default();
        for (key, value) in keys {
            layer
                .set_str(key, value)
                .unwrap_or_else(|err| panic!("fixture sets {key:?}: {err}"));
        }
        layer
    }

    fn nothing_stated() -> Stated {
        Stated::new(ConfigLayer::default(), ConfigLayer::default())
    }

    /// A stock client states nothing, so nothing travels and the host defaults
    /// every axis itself. This is what lets a default install create a session
    /// on a host whose model has a narrower thinking vocabulary than the
    /// built-in fallback names.
    #[test]
    fn creator_settings_are_empty_when_nothing_is_stated() {
        // The fallback is baked into the effective config, which is exactly
        // why value alone cannot decide this.
        let config = Config::default();
        assert!(config.thinking.is_some());
        assert_eq!(
            creator_settings(&args(&["aj"]), &config, &nothing_stated()),
            None
        );
    }

    /// A written config entry is a statement, so it travels even when it names
    /// the same value the built-in fallback would have produced.
    #[test]
    fn creator_settings_carry_written_config_entries() {
        let config = Config {
            thinking: Some(aj_conf::ConfigThinkingLevel::XHigh),
            ..Config::default()
        };
        let stated = Stated::new(wrote(&[("thinking", "xhigh")]), ConfigLayer::default());
        let settings = creator_settings(&args(&["aj"]), &config, &stated).expect("stated");
        assert_eq!(settings.thinking.as_deref(), Some("xhigh"));
        // Untouched axes stay unstated rather than riding along.
        assert_eq!(settings.model, None);
        assert_eq!(settings.speed, None);
        assert_eq!(settings.verbosity, None);
        assert_eq!(settings.thinking_display, None);
    }

    #[test]
    fn creator_settings_carry_only_stated_oracle_choices() {
        assert!(creator_settings(&args(&["aj"]), &Config::default(), &nothing_stated()).is_none());
        let config = Config {
            oracle_model_api: Some("openai".into()),
            oracle_model_name: Some("advisor".into()),
            oracle_thinking: Some(aj_conf::ConfigThinkingLevel::Off),
            oracle_verbosity: Some(aj_conf::ConfigVerbosity::High),
            ..Config::default()
        };
        let stated = Stated::new(
            wrote(&[
                ("oracle_model_api", "openai"),
                ("oracle_model_name", "advisor"),
                ("oracle_thinking", "off"),
                ("oracle_verbosity", "high"),
            ]),
            ConfigLayer::default(),
        );
        assert_eq!(
            creator_settings(&args(&["aj"]), &config, &stated),
            Some(SessionSettings {
                oracle_model: Some(ModelSelection {
                    api: "openai".into(),
                    name: "advisor".into(),
                    url: None
                }),
                oracle_thinking: Some("off".into()),
                oracle_verbosity: Some("high".into()),
                ..Default::default()
            })
        );
    }

    #[test]
    fn creator_settings_carry_named_speed_without_an_oracle_axis() {
        let config = Config {
            speed: Some(" Priority_2 ".parse().unwrap()),
            ..Config::default()
        };
        let stated = Stated::new(wrote(&[("speed", "priority_2")]), ConfigLayer::default());
        let settings = creator_settings(&args(&["aj"]), &config, &stated).unwrap();
        assert_eq!(settings.speed.as_deref(), Some("priority_2"));
        assert_eq!(settings.oracle(), SessionSettings::default());
    }

    /// The CLI wins over config, and a pinned model travels as the triple the
    /// host resolves against its own catalog.
    #[test]
    fn creator_settings_carry_the_cli_selection() {
        let mut config = Config::default();
        config.model_api = Some("openai".to_string());
        config.model_name = Some("from-config".to_string());
        config.speed = Some(aj_conf::ConfigSpeed::Standard);
        config.thinking = Some(aj_conf::ConfigThinkingLevel::High);
        let settings = creator_settings(
            &args(&[
                "aj",
                "--model-name",
                "from-cli",
                "--model-url",
                "https://proxy.example/v1",
                "--speed",
                "fast",
                "--thinking",
                "off",
            ]),
            &config,
            &Stated::new(
                ConfigLayer::default(),
                wrote(&[("thinking", "high"), ("speed", "standard")]),
            ),
        )
        .expect("stated");
        assert_eq!(
            settings.model,
            Some(ModelSelection {
                api: "openai".to_string(),
                url: Some("https://proxy.example/v1".to_string()),
                name: "from-cli".to_string(),
            }),
        );
        assert_eq!(settings.speed.as_deref(), Some("fast"));
        assert_eq!(settings.thinking.as_deref(), Some("off"));
    }

    /// Clap reads `AJ_THINKING` in an isolated child process so no environment
    /// mutation can race this test binary's parallel argument parsing. The
    /// child then crosses the connect create boundary, where an environment
    /// value must count as creator-stated rather than as a config fallback.
    #[test]
    fn aj_thinking_environment_is_creator_stated_on_connect() {
        const CHILD_SENTINEL: &str = "AJ_TEST_CONNECT_THINKING_CHILD_SENTINEL";

        if let Some(sentinel) = std::env::var_os(CHILD_SENTINEL) {
            let parsed = args(&["aj", "connect", "http://host:6161", "--new"]);
            assert_eq!(
                parsed.thinking,
                Some(aj_conf::ConfigThinkingLevel::Low),
                "clap did not read AJ_THINKING",
            );
            let settings = creator_settings(&parsed, &Config::default(), &nothing_stated())
                .expect("the environment value is creator-stated");
            assert_eq!(settings.thinking.as_deref(), Some("low"));
            std::fs::write(sentinel, "observed").expect("write the child sentinel");
            return;
        }

        let dir = TempDir::new().expect("sentinel tempdir");
        let sentinel = dir.path().join("observed");
        let output =
            std::process::Command::new(std::env::current_exe().expect("locate this test binary"))
                .args([
                    "--exact",
                    "connect::tests::aj_thinking_environment_is_creator_stated_on_connect",
                    "--nocapture",
                ])
                .env("AJ_THINKING", "low")
                .env(CHILD_SENTINEL, &sentinel)
                .output()
                .expect("run the isolated parser child");

        assert!(
            output.status.success(),
            "isolated parser child failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert_eq!(
            std::fs::read_to_string(sentinel).expect("the exact child test ran"),
            "observed",
        );
    }

    #[tokio::test]
    async fn connect_sends_nothing_after_an_older_protocol_hello() {
        for protocol in 1..aj_wire::PROTOCOL_VERSION {
            let (url, requests, serving) = counted_protocol_peer(protocol, "old-protocol").await;
            let parsed = args(&["aj", "connect", &url, "--new"]);
            let launch = parsed.connect_launch().expect("connect launch");

            let error = match connect(&parsed, &Config::default(), &nothing_stated(), &launch).await
            {
                Ok(_) => panic!("protocol {protocol} connected to this client"),
                Err(error) => error,
            };

            assert!(
                format!("{error:#}").contains(&format!("protocol {protocol}"))
                    && format!("{error:#}")
                        .contains(&format!("speaks {}", aj_wire::PROTOCOL_VERSION)),
                "the mismatch was not surfaced: {error:#}",
            );
            assert_eq!(
                requests.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "connect sent a read, create, or command after the failed hello",
            );
            serving.abort();
        }
    }

    /// A real host behind a real loopback control port, with the [`Control`] a
    /// client drives it through.
    ///
    /// Session selection reads what the host publishes, so both the archive
    /// and the read that answers it cross the wire. The store is the guard's,
    /// so nothing outlives the test.
    struct Peer {
        _dir: TempDir,
        host: SessionHost,
        server: RemoteServer,
        control: Control,
    }

    impl Peer {
        async fn start() -> Self {
            let dir = TempDir::new().expect("tempdir");
            let host = scripted_host(
                &dir,
                scripted(Vec::new(), 0, Duration::ZERO),
                HostHandles::new(&dir),
                None,
            );
            let server =
                RemoteServer::bind(host.clone(), addr("127.0.0.1:0"), IdentityGate::local())
                    .await
                    .expect("bind a loopback control port");
            let control = Control::remote(RemoteClient::new(&server.url()).expect("client"));
            Self {
                _dir: dir,
                host,
                server,
                control,
            }
        }

        /// A session on the host, which is the only way a fresh one holds any.
        async fn create(&self) -> String {
            bounded(
                "a create",
                self.control.create(None, None, None, None, None),
            )
            .await
            .expect("create a session")
        }

        async fn archive(&self, session: &str) {
            bounded(
                "an archive",
                self.control
                    .command(session, Command::Archive { archived: true }),
            )
            .await
            .expect("archive the session");
        }

        async fn rows(&self) -> Vec<SessionSummary> {
            bounded("the session list", self.control.sessions())
                .await
                .expect("the session list")
                .sessions
        }

        async fn row(&self, session: &str) -> SessionSummary {
            self.rows()
                .await
                .into_iter()
                .find(|summary| summary.id == session)
                .unwrap_or_else(|| panic!("{session} is in the host's directory"))
        }

        /// Dial this peer the way `aj connect <url> [argv...]` does, from argv
        /// through the handshake to the session it opens with.
        async fn dial(&self, argv: &[&str]) -> Connected {
            self.try_dial(argv).await.expect("connect to the host")
        }

        /// [`Self::dial`] with the refusal kept, for the argv `connect` turns
        /// down.
        async fn try_dial(&self, argv: &[&str]) -> Result<Connected> {
            let url = self.server.url();
            let mut line = vec!["aj", "connect", &url];
            line.extend_from_slice(argv);
            let args = Args::try_parse_from(&line)?;
            let launch = args
                .connect_launch()
                .expect("connect args parse as connect");
            bounded(
                "connect to resolve a session",
                connect(&args, &Config::default(), &nothing_stated(), &launch),
            )
            .await
        }

        async fn shutdown(self) {
            self.host.shutdown().await;
            self.server.shutdown().await;
        }
    }

    #[tokio::test]
    async fn explicit_model_components_travel_for_both_roles_even_when_equal_to_defaults() {
        let peer = Peer::start().await;
        let defaults = Config::default();

        let url = peer.server.url();
        let args = args(&["aj", "connect", &url, "--new"]);
        let launch = args.connect_launch().expect("connect launch");

        for (api, name, prefix) in [
            (
                defaults.model_api.as_deref().unwrap(),
                defaults.model_name.as_deref().unwrap(),
                "",
            ),
            (
                defaults.oracle_model_api.as_deref().unwrap(),
                defaults.oracle_model_name.as_deref().unwrap(),
                "oracle_",
            ),
        ] {
            for (key, value, project) in [
                ("model_name", name, false),
                ("model_api", api, true),
                ("model_url", "https://proxy.example.test", true),
            ] {
                let key = format!("{prefix}{key}");
                let layer = wrote(&[(&key, value)]);
                let config = layer.overlay_onto(&defaults);
                let stated = if project {
                    Stated::new(ConfigLayer::default(), layer)
                } else {
                    Stated::new(layer, ConfigLayer::default())
                };
                // The host's scripted catalog cannot serve the client's model.
                // Silently dropping the explicit selection would make this succeed.
                let error = bounded(
                    "the host to validate an explicit model choice",
                    connect(&args, &config, &stated, &launch),
                )
                .await
                .err()
                .expect("an explicit unsupported model choice must be refused");
                assert!(
                    format!("{error:#}")
                        .contains(&format!("model {api}/{name} is not in the host catalog")),
                    "{key}: {error:#}",
                );
            }
        }
        peer.shutdown().await;
    }

    #[tokio::test]
    async fn unavailable_client_selections_block_creation_but_not_attachment() {
        let peer = Peer::start().await;
        let session = peer.create().await;
        let url = peer.server.url();
        for key in ["model_api", "oracle_model_api"] {
            let layer = wrote(&[(key, "openai")]);
            let config = layer.overlay_onto(&Config::default());
            let stated = Stated::new(layer, ConfigLayer::default());
            for suffix in [vec![], vec![session.as_str()], vec!["--new"]] {
                let mut argv = vec!["aj", "connect", &url];
                argv.extend(&suffix);
                let parsed = args(&argv);
                let launch = parsed.connect_launch().expect("connect launch");
                let result = bounded(
                    "connect with client defaults",
                    connect(&parsed, &config, &stated, &launch),
                )
                .await;
                if suffix == ["--new"] {
                    let error = result.err().expect("host rejects the unavailable pair");
                    let name = if key == "model_api" {
                        config.model_name.as_deref()
                    } else {
                        config.oracle_model_name.as_deref()
                    }
                    .unwrap();
                    assert!(
                        format!("{error:#}")
                            .contains(&format!("model openai/{name} is not in the host catalog")),
                        "{error:#}"
                    );
                } else {
                    let attached = result.expect("attach ignores client model defaults");
                    assert_eq!(attached.session, session);
                    assert!(!attached.created);
                }
            }
        }
        peer.shutdown().await;
    }

    #[tokio::test]
    async fn account_flags_apply_only_on_creation_and_attachment_preserves_selection() {
        let peer = Peer::start().await;
        let auth = aj_models::auth::AuthStorage::new(peer._dir.path().join("auth.json"));
        for label in ["", "work", "default"] {
            auth.insert_account(
                "scripted",
                label,
                aj_models::auth::AuthCredential::ApiKey {
                    key: format!("fake-{label}"),
                },
            )
            .await
            .unwrap();
        }
        for (flags, selected) in [
            (vec!["--account", "work"], Some("work")),
            (vec!["--account", ""], Some("")),
            (vec!["--account", "default"], Some("default")),
            (vec!["--default-account"], None),
            (vec![], None),
        ] {
            let mut argv = vec!["--new"];
            argv.extend(flags);
            let created = peer.dial(&argv).await;
            assert!(created.created);
            let session = created.session;
            let attached = peer.dial(&[&session]).await;
            assert!(!attached.created);
            assert_eq!(attached.session, session);
            assert_eq!(
                peer.control
                    .accounts(&session, None)
                    .await
                    .unwrap()
                    .selected
                    .as_deref(),
                selected
            );

            for flags in [
                vec!["--account", "work"],
                vec!["--account", ""],
                vec!["--default-account"],
            ] {
                let mut argv = vec![session.as_str()];
                argv.extend(flags);
                let error = peer
                    .try_dial(&argv)
                    .await
                    .err()
                    .expect("explicit attach choice refused");
                assert!(error.downcast_ref::<clap::Error>().is_some(), "{error:#}");
                assert_eq!(
                    peer.control
                        .accounts(&session, None)
                        .await
                        .unwrap()
                        .selected
                        .as_deref(),
                    selected
                );
            }
        }
        let error = peer
            .try_dial(&["--new", "--account", "missing"])
            .await
            .err()
            .expect("missing creation account refused");
        assert!(format!("{error:#}").contains("missing"));
        peer.shutdown().await;
    }

    #[tokio::test]
    async fn connect_new_selection_preserves_env_stated_on_both_sides_of_the_subcommand() {
        let peer = Peer::start().await;
        let existing = peer.create().await;
        let expected = BTreeMap::from([
            ("AFTER".to_string(), "two".to_string()),
            ("BEFORE".to_string(), "one".to_string()),
        ]);
        let url = peer.server.url();
        let parsed = args(&[
            "aj",
            "--env",
            "BEFORE=one",
            "connect",
            &url,
            "--new",
            "--env",
            "AFTER=two",
        ]);
        let launch = parsed.connect_launch().expect("connect launch");
        let connected = bounded(
            "connect to create with the complete environment",
            connect(&parsed, &Config::default(), &nothing_stated(), &launch),
        )
        .await
        .expect("remote connect creates through Control");
        let session = connected.session;
        assert!(connected.created, "connect attached instead of creating");
        assert_ne!(session, existing, "--new reused the existing session");
        assert_eq!(
            peer.rows().await.len(),
            2,
            "connect minted exactly one session"
        );

        let handles = peer
            .host
            .local_handles(&session)
            .await
            .expect("the created session is live on the real host");
        let log = handles.log.lock().await;
        assert_eq!(log.all().session_env(), Some(&expected));
        assert_eq!(
            log.all()
                .entries_in_order()
                .iter()
                .filter(|entry| {
                    matches!(entry.entry, aj_session::LogEntryKind::EnvChange { .. })
                })
                .count(),
            1,
            "connect did not record exactly one initial environment map"
        );
        drop(log);
        peer.shutdown().await;
    }

    #[tokio::test]
    async fn bare_connect_skips_other_projects_but_an_explicit_suffix_reaches_them() {
        use aj_agent::{events::AgentId, message::AgentMessage};
        use aj_models::types::{Message, UserMessage};
        use aj_session::{LogEntryKind, ProjectSessions, SessionLog};

        let peer = Peer::start().await;
        let root = peer._dir.path();
        let other = ProjectSessions::for_project(
            root.join("sessions/sessions.sqlite3"),
            root.join("other"),
            "other".into(),
        )
        .with_working_directory(root.to_owned());
        let mut log = SessionLog::create(&other).unwrap();
        log.append(
            AgentId::Main,
            LogEntryKind::Message {
                message: AgentMessage::wire(Message::User(UserMessage::text("outside"))),
            },
        )
        .unwrap();
        let session = log.session_id().to_owned();
        let thread = log.current_branch_id().unwrap();
        drop(log);

        assert!(peer.row(&session).await.other_project);
        let refused = peer
            .try_dial(&[])
            .await
            .err()
            .expect("nothing local to resume");
        assert!(
            refused.to_string().contains("no sessions to resume"),
            "{refused:#}"
        );
        let explicit = peer.dial(&[&thread.simple().to_string()[24..]]).await;
        assert_eq!(explicit.session, session);
        assert_eq!(explicit.thread, Some(thread));
        let local = peer.create().await;
        assert_eq!(peer.dial(&[]).await.session, local);
        peer.shutdown().await;
    }

    /// Bare connect takes the newest session its user is not done with, so an
    /// archived row is passed over even when it is the one the rule would
    /// otherwise have landed on.
    #[tokio::test]
    async fn bare_connect_passes_over_an_archived_session() {
        let peer = Peer::start().await;
        let older = peer.create().await;
        let newer = peer.create().await;
        // The premise: unarchived, `newer` is what bare connect picks, so
        // archiving it is what the next dial is answering. Without this the
        // test measures nothing.
        assert_eq!(
            peer.dial(&[]).await.session,
            newer,
            "the fixture's second session is not the one bare connect takes"
        );

        peer.archive(&newer).await;
        assert!(
            peer.row(&newer).await.archived,
            "the archive command did not set the bit the host publishes"
        );

        let connected = peer.dial(&[]).await;
        assert_eq!(
            connected.session, older,
            "bare connect attached the archived session"
        );
        assert!(
            !connected.created,
            "bare connect created a session instead of attaching the unarchived one"
        );
        peer.shutdown().await;
    }

    #[tokio::test]
    async fn bare_connect_without_a_resumable_session_fails_without_creating_one() {
        for archived in [false, true] {
            let peer = Peer::start().await;
            if archived {
                let only = peer.create().await;
                peer.archive(&only).await;
            }
            let before = peer.rows().await;
            assert_eq!(before.len(), usize::from(archived));
            assert!(before.iter().all(|row| row.archived));

            let error = peer.try_dial(&[]).await.err().expect("nothing to resume");
            let message = format!("{error:#}");
            assert!(message.contains("no sessions to resume"), "{message}");
            assert!(message.contains("aj connect <url> --new"), "{message}");
            let after = peer.rows().await;
            assert_eq!(
                after.iter().map(|row| &row.id).collect::<Vec<_>>(),
                before.iter().map(|row| &row.id).collect::<Vec<_>>(),
                "failed resume created a session",
            );
            assert!(after.iter().all(|row| row.archived));

            let created = peer.dial(&["--new"]).await;
            assert!(created.created);
            assert_eq!(peer.rows().await.len(), before.len() + 1);
            peer.shutdown().await;
        }
    }

    /// Naming a session is asking for that one: the archived bit puts a
    /// session away rather than closing it, so an explicit id is answered
    /// whatever the bit says.
    #[tokio::test]
    async fn an_explicit_id_resolves_an_archived_session() {
        let peer = Peer::start().await;
        let put_away = peer.create().await;
        peer.archive(&put_away).await;
        assert!(
            peer.row(&put_away).await.archived,
            "the archive command did not set the bit the host publishes"
        );

        let connected = peer.dial(&[&put_away]).await;
        assert_eq!(
            connected.session, put_away,
            "an explicit id did not attach the archived session it named"
        );
        assert!(
            !connected.created,
            "an explicit id created a session instead of attaching the one it named"
        );
        peer.shutdown().await;
    }

    /// An explicit id the host does not list is refused here, before any
    /// terminal work, so the failure is an ordinary CLI error naming the id
    /// rather than a TUI that opens on nothing. The id is quoted, so an empty
    /// or control-laden one still reads on the terminal.
    #[tokio::test]
    async fn an_unlisted_explicit_id_is_refused_before_the_terminal() {
        let peer = Peer::start().await;
        peer.create().await;

        for id in ["nosuchsession", "", "bad\x1b[2Jid"] {
            let err = match peer.try_dial(&[id]).await {
                Ok(connected) => panic!("{id:?} attached {}", connected.session),
                Err(err) => format!("{err:#}"),
            };
            assert!(
                err.contains(&format!("unknown session {id:?}")),
                "the refusal does not name the id it turned down: {err}"
            );
        }
        assert_eq!(
            peer.rows().await.len(),
            1,
            "a refused id left a session behind on the host"
        );
        peer.shutdown().await;
    }

    /// `--new` with launch input creates. The grammar puts that input in the
    /// session-id slot, and a run that read it as an id would attach nothing
    /// and leave the host without the session it was asked for.
    ///
    /// The prompt's text goes nowhere here: `connect` resolves a session and
    /// the shell submits the turn later, so what it carries is pinned in the
    /// composed world instead.
    #[tokio::test]
    async fn new_with_launch_input_creates_a_session() {
        let peer = Peer::start().await;
        let held = peer.create().await;
        // Every assertion below reads against this one row. Without it a create
        // and an attach leave the same count behind.
        assert_eq!(
            peer.rows().await.len(),
            1,
            "the fixture host does not hold the single session the counts are read against",
        );

        let connected = peer
            .dial(&["--new", "Reply with the single word: ok"])
            .await;

        let rows = peer.rows().await;
        assert_eq!(
            rows.len(),
            2,
            "the host holds {} sessions, so the run created none",
            rows.len(),
        );
        assert!(
            rows.iter().any(|summary| summary.id == connected.session),
            "connect opened {} which the host does not hold",
            connected.session,
        );
        assert_ne!(
            connected.session, held,
            "--new attached the session the host already held",
        );
        assert!(
            connected.created,
            "connect reported a resume for the session it minted",
        );
        peer.shutdown().await;
    }

    /// Launch input that happens to name a session the host holds is still
    /// launch input: under `--new` the id slot carries no id at all, so the
    /// run creates rather than attaching what the prompt spells.
    #[tokio::test]
    async fn new_creates_when_the_launch_input_names_a_session() {
        let peer = Peer::start().await;
        let held = peer.create().await;
        // Every assertion below reads against this one row. Without it a create
        // and an attach leave the same count behind.
        assert_eq!(
            peer.rows().await.len(),
            1,
            "the fixture host does not hold the single session the counts are read against",
        );

        let connected = peer.dial(&["--new", &held]).await;

        assert_ne!(
            connected.session, held,
            "the launch input was resolved as the session to attach",
        );
        assert_eq!(
            peer.rows().await.len(),
            2,
            "the run attached the session its prompt spelled instead of creating one",
        );
        assert!(
            connected.created,
            "connect reported a resume for the session it minted",
        );
        peer.shutdown().await;
    }
}
