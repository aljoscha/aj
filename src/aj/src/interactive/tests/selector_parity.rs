use super::*;

async fn host(dir: &TempDir, name: &str) -> RemoteHost {
    let handles = crate::remote::tests::HostHandles::new(dir);
    host_with_handles(dir, name, handles).await
}

async fn host_with_handles(
    dir: &TempDir,
    name: &str,
    handles: crate::remote::tests::HostHandles,
) -> RemoteHost {
    let provider = crate::remote::tests::scripted(vec![], 0, Duration::ZERO);
    let mut run = crate::remote::tests::snapshot(provider);
    let model = ModelInfo {
        provider: "openai".into(),
        api: "openai-responses".into(),
        id: format!("{name}-first"),
        name: format!("{name} first"),
        base_url: "https://unused.invalid/v1".into(),
        reasoning: true,
        reasoning_options: vec![aj_models::registry::ReasoningOption::Effort {
            values: vec![
                aj_models::types::ThinkingLevel::Low,
                aj_models::types::ThinkingLevel::High,
            ],
        }],
        ..aj_app::test_support::scripted_model_info()
    };
    run.main.model_key = (model.provider.clone(), model.id.clone());
    run.main.model_info = Arc::new(model.clone());
    run.main.thinking = Some(ThinkingConfig::Low);
    let second = ModelInfo {
        id: format!("{name}-second"),
        name: format!("{name} second"),
        ..model.clone()
    };
    let mut setup = crate::remote::tests::host_setup(dir, run, handles, Some(name));
    setup
        .auth
        .set_runtime_api_key("openai", "host-key".into())
        .await;
    let unavailable = ModelInfo {
        provider: "selector-no-credentials".into(),
        id: "unavailable".into(),
        name: "unavailable".into(),
        ..model.clone()
    };
    assert!(!setup.auth.has_auth(&unavailable.provider).await.unwrap());
    setup.catalog = Arc::new(vec![model, second, unavailable]);
    let host = aj_app::host::Host::new(setup).unwrap();
    let server = crate::remote::RemoteServer::bind(
        host.clone(),
        "127.0.0.1:0".parse().unwrap(),
        crate::remote::IdentityGate::local(),
    )
    .await
    .unwrap();
    RemoteHost { host, server }
}

/// Open the way the command does, keeping the fetch instead of parking it, so
/// the test drives the fill itself.
fn open(world: &World, shell: &Rc<RefCell<Shell>>, action: CommandAction) -> SelectorFetch {
    let thinking = match action {
        CommandAction::OpenThinkingSelector => true,
        CommandAction::OpenModelSelector => false,
        other => panic!("not a selector: {other:?}"),
    };
    open_host_selector(world, shell, thinking, editing_target(world, shell).into())
}

async fn focus(world: &mut World, shell: &Rc<RefCell<Shell>>, app: &mut AsyncApp, session: &str) {
    apply_focus_request(app, shell, world, FocusRequest::Resume(session.into())).await;
    settle_pending_transition(app, shell, world).await;
    assert_eq!(world.session(), session);
}

#[tokio::test]
async fn selector_parity_host_catalog_and_confirmations_local_direct_gateway() {
    for mode in ["local", "direct", "gateway"] {
        let left_dir = TempDir::new().unwrap();
        let right_dir = TempDir::new().unwrap();
        let client_dir = TempDir::new().unwrap();
        let left = host(&left_dir, "selector-left").await;
        let right = if mode == "gateway" {
            Some(host(&right_dir, "selector-right").await)
        } else {
            None
        };
        let session = left.host.create().await.unwrap();
        let other_host = right.as_ref().unwrap_or(&left);
        let other = other_host.host.create().await.unwrap();
        let opening = left.host.local_handles(&session).await.unwrap();
        let elsewhere = other_host.host.local_handles(&other).await.unwrap();
        let other_before = elsewhere.run_config.lock().unwrap().main.model_key.clone();
        // A retained, recorded child is the input to a settings edit. No agent
        // inference is needed to establish that state.
        let sub = 1;
        let model = opening.run_config.lock().unwrap().main.clone();
        let mut agent = aj_agent::Agent::with_provider(
            opening.env.working_directory.clone(),
            Vec::new(),
            Vec::new(),
            Arc::clone(&model.provider),
            Arc::clone(&model.model_info),
            model.stream_options.clone(),
            model.thinking.clone(),
            Arc::new(aj_agent::store::MemoryStore::default()),
            aj_agent::TaskRegistry::default(),
        );
        agent.set_agent_id(AgentId::Sub(sub));
        opening
            .registry
            .insert(sub, Arc::new(tokio::sync::Mutex::new(agent)));
        {
            let mut log = opening.log.lock().await;
            // A sub-agent runs in a stored session, which a prompt makes.
            let prompt = aj_models::types::UserMessage::text("delegate");
            let prompt = aj_models::types::Message::User(prompt);
            let prompt = aj_agent::message::AgentMessage::wire(prompt);
            let parent = log
                .append(
                    aj_agent::events::AgentId::Main,
                    aj_session::LogEntryKind::Message { message: prompt },
                )
                .expect("the prompt that stores the session")
                .id;
            log.append_subagent_spawn(
                sub,
                parent,
                "existing child",
                "agent",
                None,
                false,
                &model.settings(),
                false,
            )
            .unwrap();
        }

        let gateway = if let Some(right) = &right {
            let gateway = RemoteGateway::over(&[&left, right]).await;
            gateway.until_sessions(2).await;
            Some(gateway)
        } else {
            None
        };
        let (url, initial, other) = if let Some(gateway) = &gateway {
            (
                gateway.url(),
                format!("{}:{session}", left.host.hello().host_id),
                format!("{}:{other}", other_host.host.hello().host_id),
            )
        } else {
            (left.url(), session.clone(), other)
        };
        let (mut world, shell) = connect_world_and_shell_at(&client_dir, &url, &[&initial]).await;
        if mode == "local" {
            world.control = Control::local(left.host.clone());
        }
        let client_catalog = Arc::clone(&world.catalog);
        assert!(!client_catalog.is_empty());
        assert!(
            client_catalog
                .iter()
                .all(|info| !info.id.starts_with("selector-"))
        );
        let (mut app, mut writer, root) = app_over(&shell).await;
        let mut watch = inert_theme_watch();

        assert_eq!(first_sub(&world.chat.borrow()), sub);
        assert!(opening.registry.get(sub).is_some());
        world.chat.borrow_mut().set_active_view(AgentId::Sub(sub));
        let mut sub_edits = Vec::new();
        for (action, query) in [
            (CommandAction::OpenModelSelector, "selector-left-second"),
            (CommandAction::OpenThinkingSelector, "high"),
        ] {
            let fetch = open(&world, &shell, action);
            assert_eq!(fetch.target, AgentId::Sub(sub).into());
            fill_host_selector(fetch).await;
            focus_overlay(&mut app, &root);
            type_text(&mut app, &mut writer, query).await;
            press(&mut app, &mut writer, b"\r").await;
            sub_edits.extend(shell.borrow().take_activity());
        }
        assert_eq!(sub_edits.len(), 2);
        focus(&mut world, &shell, &mut app, &other).await;
        apply_selector_activity(&mut world, &shell, &mut watch, sub_edits).await;
        {
            let overrides = opening.sub_overrides.lock().unwrap();
            let staged = overrides
                .get(&sub)
                .expect("opening host's sub was targeted");
            assert_eq!(staged.thinking, Some(Some(ThinkingConfig::High)));
            assert_eq!(staged.bundle.as_ref().unwrap().1.id, "selector-left-second");
        }
        assert!(elsewhere.sub_overrides.lock().unwrap().is_empty());
        assert_eq!(
            opening.run_config.lock().unwrap().main.model_key.1,
            "selector-left-first"
        );
        assert_eq!(
            opening.run_config.lock().unwrap().main.thinking,
            Some(ThinkingConfig::Low)
        );
        focus(&mut world, &shell, &mut app, &initial).await;
        world.chat.borrow_mut().set_active_view(AgentId::Main);

        for (action, query) in [
            (CommandAction::OpenModelSelector, "selector-left-second"),
            (CommandAction::OpenThinkingSelector, "high"),
        ] {
            focus(&mut world, &shell, &mut app, &initial).await;
            let fetch = open(&world, &shell, action);
            let select = fetch.select.upgrade().unwrap();
            focus_overlay(&mut app, &root);
            fill_host_selector(fetch).await;
            let labels = select.borrow().visible_labels();
            if action == CommandAction::OpenModelSelector {
                assert_eq!(
                    labels,
                    ["selector-left first (current)", "selector-left second"]
                );
            } else {
                assert_eq!(labels, ["low (current)", "high"]);
            }
            type_text(&mut app, &mut writer, query).await;
            press(&mut app, &mut writer, b"\r").await;
            let edits = shell.borrow().take_activity();
            assert_eq!(edits.len(), 1);
            focus(&mut world, &shell, &mut app, &other).await;
            apply_selector_activity(&mut world, &shell, &mut watch, edits).await;
            assert_eq!(
                opening.run_config.lock().unwrap().main.model_key.1,
                "selector-left-second",
                "{mode}: model confirmation belongs to the opening session"
            );
            assert_eq!(
                elsewhere.run_config.lock().unwrap().main.model_key,
                other_before
            );
            assert_eq!(
                elsewhere.run_config.lock().unwrap().main.thinking,
                Some(ThinkingConfig::Low)
            );
        }
        assert_eq!(
            opening.run_config.lock().unwrap().main.thinking,
            Some(ThinkingConfig::High)
        );
        assert!(
            Arc::ptr_eq(&client_catalog, &world.catalog),
            "no global catalog proxy"
        );
        focus(&mut world, &shell, &mut app, &initial).await;
        // Branch-draft ownership is a UI rule, independent of transport.
        if mode == "local" {
            for disposition in ["stage", "rearm", "switch"] {
                let anchor = Rc::clone(&shell.borrow().view().fork_draft);
                arm_fork(&anchor, "opening-thread".into());
                let fetch = open(&world, &shell, CommandAction::OpenModelSelector);
                fill_host_selector(fetch).await;
                focus_overlay(&mut app, &root);
                type_text(&mut app, &mut writer, "selector-left-first").await;
                press(&mut app, &mut writer, b"\r").await;
                let edits = shell.borrow().take_activity();
                assert_eq!(edits.len(), 1);
                if disposition == "rearm" {
                    arm_fork(&anchor, "different-thread".into());
                }
                if disposition == "switch" {
                    focus(&mut world, &shell, &mut app, &other).await;
                }
                apply_selector_activity(&mut world, &shell, &mut watch, edits).await;
                let staged = anchor
                    .borrow()
                    .as_ref()
                    .and_then(|draft| draft.changes.settings.model.clone());
                if disposition == "switch" {
                    // Switching parks the opening draft. A delayed choice
                    // still belongs there, never in the newly focused editor.
                    assert!(shell.borrow().view().fork_draft.borrow().is_none());
                }
                if disposition == "rearm" {
                    assert!(
                        staged.is_none(),
                        "a different draft must not receive this choice"
                    );
                } else {
                    assert_eq!(staged.unwrap().name, "selector-left-first");
                }
                assert_eq!(
                    opening.run_config.lock().unwrap().main.model_key.1,
                    "selector-left-second"
                );
                assert_eq!(
                    elsewhere.run_config.lock().unwrap().main.model_key,
                    other_before
                );
                focus(&mut world, &shell, &mut app, &initial).await;
            }
        }
        if let Some(gateway) = gateway {
            gateway.shutdown().await;
        }
        left.shutdown().await;
        if let Some(right) = right {
            right.shutdown().await;
        }
    }
}

#[tokio::test]
async fn selector_parity_unsupported_and_disconnected_have_no_fallback() {
    let host_dir = TempDir::new().unwrap();
    let client_dir = TempDir::new().unwrap();
    let remote = host(&host_dir, "selector-errors").await;
    let (mut world, shell) = connect_world_and_shell(&client_dir, &remote, &["--new"]).await;
    let (mut app, mut writer, root) = app_over(&shell).await;
    for (url, expected) in [
        (
            format!("{}/unsupported", remote.url()),
            "too old for model options",
        ),
        (dead_url().await, "Could not use the host"),
    ] {
        world.control = Control::remote(crate::remote::RemoteClient::new(&url).unwrap());
        for action in [
            CommandAction::OpenModelSelector,
            CommandAction::OpenThinkingSelector,
        ] {
            let fetch = open(&world, &shell, action);
            let select = fetch.select.upgrade().unwrap();
            fill_host_selector(fetch).await;
            assert!(select.borrow().visible_labels()[0].contains(expected));
            focus_overlay(&mut app, &root);
            press(&mut app, &mut writer, b"\r").await;
            assert!(shell.borrow().take_activity().is_empty());
            press(&mut app, &mut writer, b"\x1b").await;
            assert!(!shell.borrow().overlays.borrow().is_open());
        }
    }
    remote.shutdown().await;
}

/// A slow host answer for a selector the user already closed must not land
/// in the selector opened afterwards for another host.
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 50-millisecond stalled selector observation"
)]
#[tokio::test]
async fn selector_parity_cancel_and_reopen_isolates_delayed_host_fill() {
    let left_dir = TempDir::new().unwrap();
    let right_dir = TempDir::new().unwrap();
    let client_dir = TempDir::new().unwrap();
    let left = host(&left_dir, "selector-delayed").await;
    let right = host(&right_dir, "selector-ready").await;
    let session = left.host.create().await.unwrap();
    let other = right.host.create().await.unwrap();
    let gateway = RemoteGateway::over(&[&left, &right]).await;
    gateway.until_sessions(2).await;
    let initial = format!("{}:{session}", left.host.hello().host_id);
    let other = format!("{}:{other}", right.host.hello().host_id);
    let (mut world, shell) =
        connect_world_and_shell_at(&client_dir, &gateway.url(), &[&initial]).await;
    let (mut app, mut writer, root) = app_over(&shell).await;
    // The first read goes to a peer that accepts the connection and holds it
    // until released.
    let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_url = format!("http://{}", stalled.local_addr().unwrap());
    let (release, released) = oneshot::channel::<()>();
    let hold = tokio::spawn(async move {
        let (socket, _) = stalled.accept().await.unwrap();
        let _ = released.await;
        drop(socket);
    });
    // Opening is synchronous: nothing here waits on the host.
    let mut fetch = open(&world, &shell, CommandAction::OpenModelSelector);
    fetch.owner.control = Control::remote(crate::remote::RemoteClient::new(&stalled_url).unwrap());
    let closed = std::rc::Weak::clone(&fetch.select);
    let pending = fill_host_selector(fetch);
    tokio::pin!(pending);
    tokio::select! {
        biased;
        _ = &mut pending => panic!("the host read must wait for its answer"),
        _ = tokio::time::sleep(Duration::from_millis(50)) => {},
    }
    focus_overlay(&mut app, &root);
    assert!(
        top_overlay_rows(&shell)
            .join("\n")
            .contains("Loading host models")
    );
    press(&mut app, &mut writer, b"\x1b").await;
    app.render(&root).unwrap();
    assert!(!shell.borrow().overlays.borrow().is_open());
    focus(&mut world, &shell, &mut app, &other).await;
    let fresh = open(&world, &shell, CommandAction::OpenModelSelector);
    let select = fresh.select.upgrade().unwrap();
    fill_host_selector(fresh).await;
    let labels = select.borrow().visible_labels();
    assert_eq!(
        labels,
        ["selector-ready first (current)", "selector-ready second"]
    );
    release.send(()).unwrap();
    hold.await.unwrap();
    pending.await;
    assert!(
        closed.upgrade().is_none(),
        "closed list is not retained by the read"
    );
    assert_eq!(
        select.borrow().visible_labels(),
        labels,
        "late reply cannot fill the new list"
    );
    assert!(shell.borrow().take_activity().is_empty());
    gateway.shutdown().await;
    left.shutdown().await;
    right.shutdown().await;
}

#[tokio::test]
async fn model_choices_follow_host_credentials_when_reopened() {
    for local in [true, false] {
        let host_dir = TempDir::new().unwrap();
        let client_dir = TempDir::new().unwrap();
        let handles = crate::remote::tests::HostHandles::new(&host_dir);
        let auth = handles.auth.clone();
        let remote = host_with_handles(&host_dir, "authenticated", handles).await;
        let (mut world, shell) = connect_world_and_shell(&client_dir, &remote, &["--new"]).await;
        if local {
            world.control = Control::local(remote.host.clone());
        }
        for (step, available) in [false, true, false].into_iter().enumerate() {
            if available {
                auth.insert_account(
                    "selector-no-credentials",
                    "test",
                    aj_models::auth::AuthCredential::ApiKey {
                        key: "test-key".into(),
                    },
                )
                .await
                .unwrap();
            } else if step > 0 {
                auth.remove_account("selector-no-credentials", "test")
                    .await
                    .unwrap();
            }
            let fetch = open(&world, &shell, CommandAction::OpenModelSelector);
            let select = fetch.select.upgrade().unwrap();
            fill_host_selector(fetch).await;
            let mut expected = vec!["authenticated first (current)", "authenticated second"];
            if available {
                expected.push("unavailable");
            }
            assert_eq!(select.borrow().visible_labels(), expected);
            let choices = world.control.models(world.session()).await.unwrap();
            assert_eq!(
                serde_json::to_value(
                    world
                        .control
                        .config(world.session(), world.client().thread())
                        .await
                        .unwrap()
                        .models
                )
                .unwrap(),
                serde_json::to_value(choices).unwrap(),
                "settings and standalone selectors share credential filtering"
            );
        }
        remote.shutdown().await;
    }
}

#[tokio::test]
async fn model_selector_does_not_require_the_config_editor_endpoint() {
    use axum::{Json, Router, routing::get};

    let host_dir = TempDir::new().unwrap();
    let client_dir = TempDir::new().unwrap();
    let remote = host(&host_dir, "catalog-only").await;
    let (mut world, shell) = connect_world_and_shell(&client_dir, &remote, &["--new"]).await;
    let catalog = remote.host.models(world.session()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/sessions/{id}/models",
        get(move || async move { Json(catalog) }),
    );
    let peer = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    world.control = Control::remote(crate::remote::RemoteClient::new(&url).unwrap());
    assert!(
        world
            .control
            .config(world.session(), world.client().thread())
            .await
            .is_err()
    );
    let fetch = open(&world, &shell, CommandAction::OpenModelSelector);
    let select = fetch.select.upgrade().unwrap();
    fill_host_selector(fetch).await;
    assert_eq!(
        select.borrow().visible_labels(),
        ["catalog-only first (current)", "catalog-only second"]
    );
    peer.abort();
    let _ = peer.await;
    remote.shutdown().await;
}

#[tokio::test]
async fn custom_models_are_selectable_through_local_and_remote_controls() {
    let dir = TempDir::new().unwrap();
    let handles = crate::remote::tests::HostHandles::new(&dir);
    let run =
        crate::remote::tests::snapshot(crate::remote::tests::scripted(vec![], 0, Duration::ZERO));
    let mut setup = crate::remote::tests::host_setup(&dir, run, handles, Some("custom-models"));
    let anonymous = ModelInfo {
        provider: "custom-no-stored-credentials".into(),
        id: "anonymous".into(),
        custom_auth: Some(aj_models::registry::CustomAuth { api_key_env: None }),
        ..aj_app::test_support::scripted_model_info()
    };
    assert!(!setup.auth.has_auth(&anonymous.provider).await.unwrap());
    let missing_env = "AJ_TEST_CUSTOM_SELECTOR_ABSENT_7635";
    assert!(std::env::var_os(missing_env).is_none());
    let unavailable = ModelInfo {
        id: "missing-env".into(),
        custom_auth: Some(aj_models::registry::CustomAuth {
            api_key_env: Some(missing_env.into()),
        }),
        ..anonymous.clone()
    };
    assert!(!std::env::var("PATH").unwrap().is_empty());
    let environment = ModelInfo {
        id: "environment".into(),
        custom_auth: Some(aj_models::registry::CustomAuth {
            api_key_env: Some("PATH".into()),
        }),
        ..anonymous.clone()
    };
    setup.catalog = Arc::new(vec![anonymous, unavailable, environment]);
    let host = aj_app::host::Host::new(setup).unwrap();
    let session = host.create().await.unwrap();
    let server = crate::remote::RemoteServer::bind(
        host.clone(),
        "127.0.0.1:0".parse().unwrap(),
        crate::remote::IdentityGate::local(),
    )
    .await
    .unwrap();
    for control in [
        Control::local(host.clone()),
        Control::remote(crate::remote::RemoteClient::new(&server.url()).unwrap()),
    ] {
        let models = control.models(&session).await.unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["anonymous", "environment"]
        );
        assert!(models.iter().all(|m| m.custom_auth.is_some()));
        let config = control.config(&session, None).await.unwrap();
        assert_eq!(config.models.len(), 2);
    }
    server.shutdown().await;
}
