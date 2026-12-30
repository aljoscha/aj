use std::collections::{BTreeMap, BTreeSet};

use aj_agent::events::{AgentEvent, AgentId, AgentSettings};
use aj_agent::message::{AgentMessage, AgentMessageKind};
use aj_models::streaming::AssistantMessageEvent;
use aj_models::types::{
    AssistantContent, AssistantMessage, ImageContent, Message, TextContent, UserContent,
};
use aj_wire::{
    AccountList, AccountRequest, AccountSelection, ArchiveRequest, CancelRequest, CompactRequest,
    CreateSessionRequest, Cursor, DecodedAgentEvent, DecodedFrame, DirectoryHost, EmptyRequest,
    EnrollHostRequest, EnvRequest, ErrorResponse, ForkRequest, Frame, Hello, HostList,
    HostNameError, HostSource, HostSummary, MAX_HOST_NAME_BYTES, MergedDirectory, ModelSelection,
    PROTOCOL_VERSION, PromptInput, PromptRequest, QueueOperation, QueueOutcome, QueueRequest,
    QueueState, RawObject, RequestBody, SessionCreated, SessionList, SessionSummary,
    SettingsOverrides, SettingsRequest, SteerRequest, TagRequest, TaskTable, ThreadId,
    decode_request, normalize_host_name,
};
use serde_json::value::RawValue;
use serde_json::{Value, json};

const EVENT_TYPES: &[&str] = &[
    "agent_start",
    "agent_end",
    "message_start",
    "message_update",
    "tool_execution_start",
    "tool_execution_update",
    "tool_execution_end",
    "task_start",
    "task_end",
    "notice",
    "warning",
    "error",
    "stream_retry",
    "compaction_start",
    "compaction_progress",
    "compaction_end",
    "queue_update",
];

const FRAME_KINDS: &[&str] = &[
    "event",
    "entries",
    "state",
    "caught_up",
    "list",
    "error",
    "reset",
    "heartbeat",
];

#[test]
fn the_current_hello_is_protocol_generation_nine() {
    assert_eq!(PROTOCOL_VERSION, 10);
}

/// Frames in the shapes that make the session reader's and the rewrite's rules
/// observable: a known and an unknown kind, host-scoped and session-scoped, a
/// payload carrying a `session` of its own, a duplicated key, a key spelled
/// with an escape, and number literals no float survives.
const FORWARDED_FRAMES: &[&str] = &[
    r#"{"kind":"reset","session":"session-1"}"#,
    r#"{"kind":"caught_up","session":"session-1","epoch":"e","last_seq":3,"tasks":[],"queues":[],"future":1e400}"#,
    r#"{"kind":"heartbeat"}"#,
    r#"{"kind":"future_frame","session":"session-1"}"#,
    r#"{"kind":"future_frame","host_scoped":true}"#,
    r#"{"kind":"future_frame","session":"session-1","payload":{"session":"nested","huge":1e400}}"#,
    r#"{"kind":"future_frame","payload":{"session":"nested"},"rows":[{"session":"row"}]}"#,
    r#"{"kind":"future_frame","session":"first","session":"last"}"#,
    r#"{"kind":"future_frame","\u0073ession":"session-1"}"#,
    r#"{"kind":"future_frame","session":"a\u0062c","big":18446744073709551616}"#,
];

fn fixture(name: &str) -> Value {
    serde_json::from_str(match name {
        "agent_events" => include_str!("fixtures/agent-events.json"),
        "frames" => include_str!("fixtures/frames.json"),
        "models" => include_str!("fixtures/models.json"),
        _ => panic!("unknown fixture {name}"),
    })
    .expect("fixture is valid JSON")
}

#[test]
fn kill_agent_requires_an_explicit_target_and_rejects_unknown_fields() {
    let request = decode_request::<aj_wire::KillAgentRequest>(br#"{"agent":{"sub":2}}"#).unwrap();
    assert_eq!(request.agent, AgentId::Sub(2));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({"agent":{"sub":2}})
    );
    assert_public_request_round_trip(request);
    for body in [
        br#"{}"#.as_slice(),
        br#"{"agent":null}"#,
        br#"{"agent":{"sub":2},"future":true}"#,
    ] {
        assert!(decode_request::<aj_wire::KillAgentRequest>(body).is_err());
    }
}

#[test]
fn command_request_shapes_are_pinned() {
    let prompt: PromptRequest = decode_request(br#"{"text":"hello"}"#).unwrap();
    assert_eq!(prompt.agent, None);
    assert!(matches!(prompt.input, PromptInput::Text { ref text } if text == "hello"));

    let blocks: PromptRequest =
        decode_request(br#"{"agent":{"sub":2},"content":[{"type":"text","text":"structured"}]}"#)
            .unwrap();
    assert_eq!(blocks.agent, Some(AgentId::Sub(2)));
    assert!(matches!(blocks.input, PromptInput::Content { ref content } if content.len() == 1));

    assert_eq!(
        serde_json::to_value(SteerRequest {
            text: "now".into(),
            agent: None,
        })
        .unwrap(),
        json!({"text":"now"})
    );
    assert_eq!(
        serde_json::to_value(CancelRequest { agent: None }).unwrap(),
        json!({})
    );
    assert_eq!(
        serde_json::to_value(QueueRequest {
            op: QueueOperation::Remove,
            agent: Some(AgentId::Main),
        })
        .unwrap(),
        json!({"op":"remove","agent":"main"})
    );
    assert_eq!(
        serde_json::to_value(QueueOutcome {
            text: Some("bring me back".into()),
        })
        .unwrap(),
        json!({"text":"bring me back"})
    );
    assert_eq!(
        serde_json::to_value(CompactRequest {
            instructions: Some("keep protocol notes".into()),
        })
        .unwrap(),
        json!({"instructions":"keep protocol notes"})
    );
}

fn assert_public_request_round_trip<T>(request: T)
where
    T: RequestBody + serde::Serialize,
{
    let encoded = serde_json::to_vec(&request).expect("the public request serializer");
    let decoded = decode_request::<T>(&encoded).expect("the closed request codec accepts it");
    assert_eq!(
        serde_json::to_value(decoded).expect("the decoded request serializes"),
        serde_json::to_value(request).expect("the original request serializes"),
    );
}

/// The strict companions deliberately duplicate the public serialization
/// surface. Every command and nested variant with data therefore crosses the
/// public serializer and the closed decoder here, so adding or dropping a
/// field on only one side is observable.
#[test]
fn every_public_command_serializer_is_accepted_by_the_closed_codec() {
    let content = || {
        vec![
            UserContent::Text(TextContent {
                text: "signed text".into(),
                text_signature: Some("opaque-signature".into()),
            }),
            UserContent::Image(ImageContent {
                data: "aW1hZ2U=".into(),
                mime_type: "image/png".into(),
            }),
        ]
    };

    assert_public_request_round_trip(CreateSessionRequest {
        host: Some("workstation".into()),
        settings: Some(session_settings()),
        prompt: Some(PromptInput::Content { content: content() }),
        tag: Some("strict requests".into()),
        env: Some(BTreeMap::from([(
            "IDENTITY".into(),
            "session-actor".into(),
        )])),
    });
    assert_public_request_round_trip(PromptRequest {
        agent: Some(AgentId::Sub(7)),
        input: PromptInput::Text {
            text: "continue".into(),
        },
    });
    assert_public_request_round_trip(PromptRequest {
        agent: Some(AgentId::Main),
        input: PromptInput::Content { content: content() },
    });
    assert_public_request_round_trip(SteerRequest {
        text: "turn left".into(),
        agent: Some(AgentId::Sub(8)),
    });
    assert_public_request_round_trip(CancelRequest {
        agent: Some(AgentId::Main),
    });
    assert_public_request_round_trip(QueueRequest {
        op: QueueOperation::Remove,
        agent: Some(AgentId::Sub(9)),
    });
    assert_public_request_round_trip(QueueRequest {
        op: QueueOperation::Clear,
        agent: None,
    });
    assert_public_request_round_trip(CompactRequest {
        instructions: Some("keep the protocol decisions".into()),
    });
    assert_public_request_round_trip(SettingsRequest {
        persist: Default::default(),
        agent: Some(AgentId::Sub(10)),
        change: session_settings(),
    });
    assert_public_request_round_trip(TagRequest {
        tag: "reviewed".into(),
    });
    assert_public_request_round_trip(ArchiveRequest { archived: true });
    assert_public_request_round_trip(aj_wire::DeleteRequest { confirm: None });
    assert_public_request_round_trip(aj_wire::DeleteRequest {
        confirm: Some(aj_wire::Deletion {
            session_deleted: false,
            threads: 1,
            entries: 3,
            agents: 0,
            revision: "opaque".into(),
        }),
    });
    assert_public_request_round_trip(EmptyRequest {});
    assert_public_request_round_trip(EnrollHostRequest {
        address: "https://host.example:6161".into(),
    });
}

#[test]
fn request_context_rejects_unknown_fields_recursively() {
    for (shape, rejected) in [
        (
            "create top level",
            decode_request::<CreateSessionRequest>(br#"{"future":true}"#).is_err(),
        ),
        (
            "create settings",
            decode_request::<CreateSessionRequest>(
                br#"{"settings":{"thinking":"high","future":true}}"#,
            )
            .is_err(),
        ),
        (
            "model selection",
            decode_request::<CreateSessionRequest>(
                br#"{"settings":{"model":{"api":"openai","name":"gpt","future":true}}}"#,
            )
            .is_err(),
        ),
        (
            "create text prompt",
            decode_request::<CreateSessionRequest>(br#"{"prompt":{"text":"hello","future":true}}"#)
                .is_err(),
        ),
        (
            "create content prompt root",
            decode_request::<CreateSessionRequest>(
                br#"{"prompt":{"content":[{"type":"text","text":"hello"}],"future":true}}"#,
            )
            .is_err(),
        ),
        (
            "command content prompt root",
            decode_request::<PromptRequest>(
                br#"{"content":[{"type":"text","text":"hello"}],"agennt":{"sub":2}}"#,
            )
            .is_err(),
        ),
        (
            "structured prompt block",
            decode_request::<PromptRequest>(
                br#"{"content":[{"type":"text","text":"hello","future":true}]}"#,
            )
            .is_err(),
        ),
        (
            "image prompt block",
            decode_request::<PromptRequest>(
                br#"{"content":[{"type":"image","data":"aW1hZ2U=","mime_type":"image/png","future":true}]}"#,
            )
            .is_err(),
        ),
        (
            "agent target",
            decode_request::<PromptRequest>(br#"{"agent":{"sub":2,"future":true},"text":"hello"}"#)
                .is_err(),
        ),
        (
            "settings change",
            decode_request::<SettingsRequest>(br#"{"thinking":"high","future":true}"#).is_err(),
        ),
    ] {
        assert!(rejected, "{shape} accepted an unknown field");
    }

    assert!(decode_request::<SteerRequest>(br#"{"text":"now","future":true}"#).is_err());
    assert!(decode_request::<CancelRequest>(br#"{"future":true}"#).is_err());
    assert!(decode_request::<QueueRequest>(br#"{"op":"clear","future":true}"#).is_err());
    assert!(decode_request::<CompactRequest>(br#"{"future":true}"#).is_err());
    assert!(decode_request::<TagRequest>(br#"{"tag":"keep","future":true}"#).is_err());
    assert!(decode_request::<ArchiveRequest>(br#"{"archived":true,"future":true}"#).is_err());
    assert!(decode_request::<ForkRequest>(br#"{"at":{"entry":"e"},"start":{"kind":"prompt","input":{"text":"first"}},"future":true}"#).is_err());
    assert!(decode_request::<aj_wire::DeleteRequest>(br#"{"thread":7}"#).is_err());
    let future = br#"{"confirm":{"session_deleted":true,"threads":1,"entries":3,"agents":0,"revision":"opaque","future":true}}"#;
    assert!(decode_request::<aj_wire::DeleteRequest>(future).is_err());
    assert!(decode_request::<EmptyRequest>(br#"{"future":true}"#).is_err());
    assert!(
        decode_request::<EnrollHostRequest>(br#"{"address":"host:6161","future":true}"#).is_err()
    );
}

#[test]
fn empty_object_commands_accept_blank_or_empty_objects_only() {
    for body in [b"".as_slice(), b" \n\t".as_slice(), b"{}".as_slice()] {
        decode_request::<EmptyRequest>(body)
            .unwrap_or_else(|error| panic!("{body:?} did not decode: {error}"));
    }
    for body in [b"null".as_slice(), b"[]".as_slice(), b"1".as_slice()] {
        assert!(
            decode_request::<EmptyRequest>(body).is_err(),
            "{body:?} decoded as an empty-object command",
        );
    }
}

#[test]
fn defaultable_commands_accept_blank_or_empty_objects() {
    for body in [b"".as_slice(), b" \n\t".as_slice(), b"{}".as_slice()] {
        let tag = decode_request::<TagRequest>(body)
            .unwrap_or_else(|error| panic!("{body:?} did not decode: {error}"));
        assert_eq!(tag, TagRequest::default());
    }
}

#[test]
fn unknown_field_diagnostics_do_not_repeat_peer_text() {
    let field = "\u{1b}[31m\\\"\u{202e}future\n";
    let mut body = json!({"text": "hello"});
    body.as_object_mut()
        .expect("the request is an object")
        .insert(field.to_string(), json!(true));
    let body = serde_json::to_vec(&body).unwrap();
    let error = decode_request::<PromptRequest>(&body).expect_err("the field is unknown");
    assert_eq!(error.to_string(), "malformed request body");
    assert!(!error.to_string().contains(field));
}

#[test]
fn shared_observation_content_remains_additively_decodable() {
    let content: UserContent = serde_json::from_value(json!({
        "type": "text",
        "text": "hello",
        "future_observation_field": {"nested": true}
    }))
    .expect("an observation keeps the existing unknown-field tolerance");
    assert!(matches!(content, UserContent::Text(_)));

    let content: UserContent = serde_json::from_value(json!({
        "type": "image",
        "data": "aW1hZ2U=",
        "mime_type": "image/png",
        "future_observation_field": {"nested": true}
    }))
    .expect("an image observation keeps the existing unknown-field tolerance");
    assert!(matches!(content, UserContent::Image(_)));
}

fn selected_model() -> ModelSelection {
    ModelSelection {
        api: "openai".into(),
        url: Some("https://models.example/v1".into()),
        name: "gpt-remote".into(),
    }
}

fn session_settings() -> SettingsOverrides {
    SettingsOverrides {
        model: Some(selected_model()),
        oracle_model: None,
        oracle_thinking: None,
        oracle_verbosity: None,
        thinking: Some("high".into()),
        thinking_display: Some("detailed".into()),
        speed: Some("standard".into()),
        verbosity: Some("medium".into()),
        account: None,
    }
}

#[test]
fn oracle_settings_roundtrip_independent_choices() {
    for value in [
        json!({}),
        json!({"oracle_model": {"api": "openai", "name": "oracle"}, "oracle_thinking": "off", "oracle_verbosity": "default"}),
        json!({"oracle_model": {"api": "openai", "name": "oracle", "url": "https://example.com"}, "oracle_thinking": "high", "oracle_verbosity": "low"}),
    ] {
        let body = serde_json::to_vec(&value).unwrap();
        let request = decode_request::<SettingsRequest>(&body).unwrap();
        assert_eq!(serde_json::to_value(&request.change).unwrap(), value);
        assert_public_request_round_trip(request.clone());
        let creation = decode_request::<CreateSessionRequest>(
            &serde_json::to_vec(&json!({"settings": value})).unwrap(),
        )
        .unwrap();
        assert_eq!(creation.settings, Some(request.change.clone()));
        let head = decode_request::<ForkRequest>(
            &serde_json::to_vec(&json!({"at": {"entry": "head"}, "start":{"kind":"prompt","input":{"text":"first"}}, "changes": {"settings": value}})).unwrap(),
        )
        .unwrap();
        assert_eq!(head.changes.settings, request.change);
        let mut recorded_value = value;
        if let Some(model) = recorded_value.get_mut("oracle_model") {
            model.as_object_mut().unwrap().remove("url");
        }
        let recorded: aj_wire::RecordedSettings =
            serde_json::from_value(recorded_value.clone()).unwrap();
        assert_eq!(
            recorded.oracle_model,
            request
                .change
                .oracle_model
                .map(|model| aj_wire::RecordedModel {
                    api: model.api,
                    name: model.name,
                })
        );
        assert_eq!(recorded.oracle_thinking, request.change.oracle_thinking);
        assert_eq!(recorded.oracle_verbosity, request.change.oracle_verbosity);
        assert_eq!(serde_json::to_value(recorded).unwrap(), recorded_value);
    }
}

#[test]
fn oracle_speed_is_not_a_request_axis_but_recorded_history_remains_readable() {
    for value in [json!("fast"), json!(null)] {
        let settings = json!({"oracle_speed": value});
        assert!(
            decode_request::<SettingsRequest>(&serde_json::to_vec(&settings).unwrap()).is_err()
        );
        assert!(
            decode_request::<CreateSessionRequest>(
                &serde_json::to_vec(&json!({"settings": settings})).unwrap()
            )
            .is_err()
        );
        assert!(
            decode_request::<ForkRequest>(
                &serde_json::to_vec(&json!({"at": {"entry": "head"}, "start":{"kind":"prompt","input":{"text":"first"}}, "changes": {"settings": settings}}))
                    .unwrap()
            )
            .is_err()
        );
    }
    let recorded: aj_wire::RecordedSettings =
        serde_json::from_value(json!({"oracle_speed": "fast"})).unwrap();
    assert_eq!(recorded.oracle_speed.as_deref(), Some("fast"));
}

#[test]
fn oracle_models_require_concrete_api_and_name() {
    for model in [
        json!({}),
        json!({"api": "openai"}),
        json!({"name": "oracle"}),
        json!({"api": "openai", "url": "https://example.com"}),
        json!({"api": null, "name": "oracle"}),
        json!({"api": "openai", "name": null}),
    ] {
        let value = json!({"oracle_model": model});
        let body = serde_json::to_vec(&value).unwrap();
        assert!(decode_request::<SettingsRequest>(&body).is_err());
        assert!(serde_json::from_value::<SettingsOverrides>(value.clone()).is_err());
        assert!(serde_json::from_value::<aj_wire::RecordedSettings>(value.clone()).is_err());
        assert!(
            decode_request::<CreateSessionRequest>(
                &serde_json::to_vec(&json!({"settings": value})).unwrap()
            )
            .is_err()
        );
        assert!(
            decode_request::<ForkRequest>(
                &serde_json::to_vec(&json!({"at": {"entry": "head"}, "start":{"kind":"prompt","input":{"text":"first"}}, "changes": {"settings": value}}))
                    .unwrap()
            )
            .is_err()
        );
    }
    assert!(
        decode_request::<SettingsRequest>(
            br#"{"oracle_model":{"api":"openai","name":"oracle","future":true}}"#
        )
        .is_err()
    );
    assert!(
        decode_request::<SettingsRequest>(br#"{"oracle_thinking":"off","future":true}"#).is_err()
    );
}

#[test]
fn oracle_projection_excludes_main_settings_and_account() {
    let main = SettingsOverrides {
        account: Some(AccountSelection {
            name: Some("work".into()),
        }),
        ..session_settings()
    };
    assert_eq!(main.oracle(), SettingsOverrides::default());
    let settings = SettingsOverrides {
        oracle_model: Some(ModelSelection {
            api: "anthropic".into(),
            name: "oracle".into(),
            url: Some("https://oracle.example".into()),
        }),
        oracle_thinking: Some("off".into()),
        oracle_verbosity: Some("default".into()),
        ..main
    };
    assert_eq!(
        serde_json::to_value(settings.oracle()).unwrap(),
        json!({
            "model": {"api": "anthropic", "name": "oracle", "url": "https://oracle.example"},
            "thinking": "off", "verbosity": "default"
        })
    );
}

#[test]
fn account_creation_distinguishes_unchanged_reset_and_exact_pins() {
    for (wire, expected) in [
        (json!({}), None),
        (json!({"account": null}), None),
        (
            json!({"account": {}}),
            Some(AccountSelection { name: None }),
        ),
        (
            json!({"account": {"name": null}}),
            Some(AccountSelection { name: None }),
        ),
        (
            json!({"account": {"name": ""}}),
            Some(AccountSelection {
                name: Some("".into()),
            }),
        ),
        (
            json!({"account": {"name": "work"}}),
            Some(AccountSelection {
                name: Some("work".into()),
            }),
        ),
    ] {
        let body = serde_json::to_vec(&json!({"settings": wire})).unwrap();
        let request = decode_request::<CreateSessionRequest>(&body).unwrap();
        assert_eq!(request.settings.as_ref().unwrap().account, expected);
        assert_public_request_round_trip(request);
        let settings = SettingsOverrides {
            account: expected.clone(),
            ..SettingsOverrides::default()
        };
        let encoded = serde_json::to_value(settings).unwrap();
        match expected {
            None => assert_eq!(encoded, json!({})),
            Some(selection) => assert_eq!(encoded, json!({"account": {"name": selection.name}})),
        }
    }
}

#[test]
fn account_commands_reset_or_pin_and_reject_misrouted_or_unknown_fields() {
    for (body, expected) in [
        (json!({"provider": "openai"}), None),
        (json!({"provider": "openai", "account": null}), None),
        (
            json!({"provider": "openai", "account": ""}),
            Some("".to_string()),
        ),
        (
            json!({"provider": "openai", "account": "Work / personal"}),
            Some("Work / personal".to_string()),
        ),
    ] {
        let request =
            decode_request::<AccountRequest>(&serde_json::to_vec(&body).unwrap()).unwrap();
        assert_eq!(request.provider, "openai");
        assert_eq!(request.account, expected);
        assert_public_request_round_trip(request);
    }
    for body in [
        json!({"account": "work"}),
        json!({"provider": "openai", "account": 1}),
        json!({"provider": "openai", "account": "work", "future": true}),
    ] {
        assert!(decode_request::<AccountRequest>(&serde_json::to_vec(&body).unwrap()).is_err());
    }
    assert!(
        decode_request::<CreateSessionRequest>(
            br#"{"settings":{"account":{"name":"work","future":true}}}"#,
        )
        .is_err()
    );
    // Even null must be rejected here, not ignored alongside a valid inference axis.
    for selection in [
        json!(null),
        json!({"name": null}),
        json!({"name": ""}),
        json!({"name": "work"}),
    ] {
        let body = serde_json::to_vec(&json!({"thinking": "high", "account": selection})).unwrap();
        assert!(decode_request::<SettingsRequest>(&body).is_err());
    }
}

#[test]
fn account_list_preserves_labels_nulls_and_additive_observations() {
    let expected = AccountList {
        provider: "openai".into(),
        selected: None,
        default: Some("".into()),
        accounts: vec!["".into(), "work".into()],
        override_active: false,
        source: "Provider default".into(),
    };
    let mut encoded = serde_json::to_value(&expected).unwrap();
    assert_eq!(
        encoded,
        json!({
            "provider": "openai", "selected": null, "default": "",
            "accounts": ["", "work"], "override_active": false, "source": "Provider default"
        })
    );
    encoded["future"] = json!(true);
    assert_eq!(
        serde_json::from_value::<AccountList>(encoded).unwrap(),
        expected
    );
}

#[test]
fn settings_use_the_cli_selection_triple_and_create_round_trips() {
    let request = SettingsRequest {
        persist: Default::default(),
        agent: None,
        change: session_settings(),
    };
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({
            "model": {
                "api":"openai",
                "url":"https://models.example/v1",
                "name":"gpt-remote"
            },
            "thinking":"high",
            "thinking_display":"detailed",
            "speed":"standard",
            "verbosity":"medium"
        })
    );

    let create = CreateSessionRequest {
        settings: Some(session_settings()),
        prompt: Some(PromptInput::Text {
            text: "start here".into(),
        }),
        tag: None,
        host: None,
        env: None,
    };
    let encoded = serde_json::to_value(&create).unwrap();
    assert_eq!(encoded["prompt"], json!({"text":"start here"}));
    assert_eq!(
        serde_json::from_value::<CreateSessionRequest>(encoded)
            .unwrap()
            .settings,
        create.settings,
    );
    assert_eq!(
        serde_json::to_value(SessionCreated {
            id: "session-1".into(),
            incomplete: None,
        })
        .unwrap(),
        json!({"id":"session-1"}),
        "a create that applied everything says only the id",
    );
    // The session exists either way, so the id is the answer and what did
    // not land rides along beside it.
    let partial = SessionCreated {
        id: "session-1".into(),
        incomplete: Some("session session-1 created, first prompt not applied: nope".into()),
    };
    let encoded = serde_json::to_value(&partial).unwrap();
    assert_eq!(
        encoded,
        json!({
            "id":"session-1",
            "incomplete":"session session-1 created, first prompt not applied: nope"
        })
    );
    assert_eq!(
        serde_json::from_value::<SessionCreated>(encoded).unwrap(),
        partial,
    );
}

/// A create may name the host it is for, in the same vocabulary a
/// directory row's `host` field and an enrolled host's id use. The field is
/// optional and additive: a client that names none sends no key at all, which
/// is what leaves the choice of host to the server that answers.
#[test]
fn a_create_names_the_host_it_is_for_or_leaves_the_choice_to_the_server() {
    let targeted = CreateSessionRequest {
        host: Some("workstation".to_string()),
        ..CreateSessionRequest::default()
    };
    assert_eq!(
        serde_json::to_value(&targeted).unwrap(),
        json!({"host": "workstation"}),
    );
    assert_eq!(
        serde_json::to_value(CreateSessionRequest::default()).unwrap(),
        json!({}),
        "a create that names no host emits no key",
    );
    // A null reads as no host named, so a client that spells the absence out
    // is not refused for it.
    for body in [
        json!({"host": "workstation"}),
        json!({"tag": "fix-auth"}),
        json!({"host": null}),
    ] {
        let expected = body.get("host").and_then(Value::as_str);
        assert_eq!(
            serde_json::from_value::<CreateSessionRequest>(body.clone())
                .unwrap_or_else(|err| panic!("{body} decodes: {err}"))
                .host
                .as_deref(),
            expected,
            "{body}",
        );
    }
}

#[test]
fn create_environment_is_optional_and_empty_is_not_absent() {
    for env in [
        None,
        Some(BTreeMap::new()),
        Some(BTreeMap::from([
            ("NAME".to_string(), " value\nwith=equals ".to_string()),
            ("EMPTY".to_string(), String::new()),
        ])),
    ] {
        let request = CreateSessionRequest {
            env: env.clone(),
            ..Default::default()
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        assert_eq!(
            decode_request::<CreateSessionRequest>(&encoded)
                .unwrap()
                .env,
            env
        );
        let json: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(json.get("env").is_some(), env.is_some());
    }
    assert!(decode_request::<CreateSessionRequest>(br#"{"env":{"KEY":42}}"#).is_err());
    assert!(decode_request::<SettingsRequest>(br#"{"env":{"KEY":"value"}}"#).is_err());
}

#[test]
fn state_frame_carries_display_settings_and_credential_warning() {
    let settings = AgentSettings {
        context_window: 0,
        provider: "openai".into(),
        model_id: "gpt-remote".into(),
        thinking: "high".into(),
        thinking_display: "detailed".into(),
        speed: "standard".into(),
        verbosity: "medium".into(),
    };
    let frame = Frame::State {
        thread: None,
        turn_interrupted: false,
        session: "session-1".into(),
        epoch: "epoch-1".into(),
        opens_block: true,
        working: false,
        settings,
        oracle_settings: None,
        goal: None,
        turn_outcome: None,
        credential_warning: Some("host credentials are missing".into()),
        sub_agents: aj_wire::LiveSubAgents::default(),
        task_notifications: Vec::new(),
        draft_context: None,
    };
    let frame = serde_json::to_value(frame).unwrap();
    assert_eq!(frame["settings"]["thinking_display"], "detailed");
    assert_eq!(frame["credential_warning"], "host credentials are missing");
}

/// Every `state` frame says which sub-agents run, not only a block's
/// opening one. A frame without the field reads as running none.
#[test]
fn every_state_frame_says_which_sub_agents_run() {
    let wire = json!({
        "kind": "state", "session": "s", "epoch": "e", "working": true,
        "settings": {
            "provider": "p", "model_id": "m", "thinking": "off",
            "thinking_display": "default", "speed": "standard", "verbosity": "default",
        },
        "goal": null,
        "sub_agents": {"running": [2], "assigned": [1, 2]},
    });
    let frame: Frame = serde_json::from_value(wire.clone()).unwrap();
    let Frame::State {
        opens_block,
        sub_agents,
        ..
    } = &frame
    else {
        panic!("a state frame");
    };
    assert!(!opens_block);
    assert_eq!(
        (&sub_agents.running, &sub_agents.assigned),
        (&vec![2], &vec![1, 2])
    );
    let sent = serde_json::to_value(&frame).unwrap();
    assert_eq!(sent["sub_agents"], wire["sub_agents"]);

    let mut without = wire;
    without.as_object_mut().unwrap().remove("sub_agents");
    let Frame::State { sub_agents, .. } = serde_json::from_value(without).unwrap() else {
        panic!("a state frame");
    };
    assert_eq!(sub_agents, aj_wire::LiveSubAgents::default());
    let idle = serde_json::to_value(Frame::State {
        thread: None,
        turn_interrupted: false,
        session: "s".into(),
        epoch: "e".into(),
        opens_block: false,
        working: false,
        settings: serde_json::from_value(sent["settings"].clone()).unwrap(),
        oracle_settings: None,
        goal: None,
        turn_outcome: None,
        credential_warning: None,
        sub_agents: aj_wire::LiveSubAgents::default(),
        draft_context: None,
        task_notifications: Vec::new(),
    });
    assert_eq!(
        idle.unwrap()["sub_agents"],
        json!({"running": [], "assigned": []})
    );
}

/// A `state` frame names the agents task notifications wait for, with how
/// many. One that names none omits the field, and a frame without the
/// field reads as none waiting.
#[test]
fn a_state_frame_says_which_task_notifications_wait() {
    let waiting = json!([{"agent_id": "main", "count": 2}, {"agent_id": {"sub": 1}, "count": 1}]);
    let mut wire = json!({
        "kind": "state", "session": "s", "epoch": "e", "working": false,
        "settings": {
            "provider": "p", "model_id": "m", "thinking": "off",
            "thinking_display": "default", "speed": "standard", "verbosity": "default",
        },
        "goal": null,
        "sub_agents": {"running": [], "assigned": []},
        "task_notifications": waiting,
    });
    let frame: Frame = serde_json::from_value(wire.clone()).unwrap();
    let Frame::State {
        task_notifications, ..
    } = &frame
    else {
        panic!("a state frame");
    };
    let counts: Vec<_> = task_notifications
        .iter()
        .map(|waiting| (waiting.agent_id, waiting.count))
        .collect();
    assert_eq!(counts, [(AgentId::Main, 2), (AgentId::Sub(1), 1)]);
    let sent = serde_json::to_value(&frame).unwrap();
    assert_eq!(sent["task_notifications"], wire["task_notifications"]);

    wire.as_object_mut().unwrap().remove("task_notifications");
    let frame: Frame = serde_json::from_value(wire).unwrap();
    assert!(matches!(&frame, Frame::State { task_notifications, .. }
        if task_notifications.is_empty()));
    let sent = serde_json::to_value(&frame).unwrap();
    assert!(sent.get("task_notifications").is_none(), "{sent}");
}

/// An accepted command's answer can confirm a change that stored no
/// entry, to the client that issued it. A `state` frame of a session that
/// is not stored carries the notice it opens with.
#[test]
fn a_command_answer_carries_a_confirmation_and_a_draft_s_state_its_context() {
    let answer = json!({"confirmation": "Thinking effort set to high."});
    let read: aj_wire::CommandAcceptance = serde_json::from_value(answer.clone()).unwrap();
    assert_eq!(
        read.confirmation.as_deref(),
        Some("Thinking effort set to high.")
    );
    assert!(read.incomplete.is_none());
    assert_eq!(serde_json::to_value(&read).unwrap(), answer);
    let empty: aj_wire::CommandAcceptance = serde_json::from_value(json!({})).unwrap();
    assert!(empty.confirmation.is_none());
    assert_eq!(serde_json::to_value(&empty).unwrap(), json!({}));

    let mut wire = json!({
        "kind": "state", "session": "s", "epoch": "e", "working": false,
        "settings": {
            "provider": "p", "model_id": "m", "thinking": "off",
            "thinking_display": "default", "speed": "standard", "verbosity": "default",
        },
        "goal": null,
        "sub_agents": {"running": [], "assigned": []},
        "draft_context": "Context:\n  - builtin",
    });
    let frame: Frame = serde_json::from_value(wire.clone()).unwrap();
    let Frame::State { draft_context, .. } = &frame else {
        panic!("a state frame");
    };
    assert_eq!(draft_context.as_deref(), Some("Context:\n  - builtin"));
    assert_eq!(
        serde_json::to_value(&frame).unwrap()["draft_context"],
        wire["draft_context"]
    );
    // A stored session's `state` has none, and does not write the key.
    wire.as_object_mut().unwrap().remove("draft_context");
    let frame: Frame = serde_json::from_value(wire).unwrap();
    assert!(
        serde_json::to_value(&frame)
            .unwrap()
            .get("draft_context")
            .is_none()
    );
}

#[test]
fn state_round_trips_independent_oracle_settings() {
    let main = AgentSettings {
        context_window: 0,
        provider: "main-provider".into(),
        model_id: "main-model".into(),
        thinking: "off".into(),
        thinking_display: "default".into(),
        speed: "standard".into(),
        verbosity: "default".into(),
    };
    let oracle = AgentSettings {
        context_window: 0,
        provider: "oracle-provider".into(),
        model_id: "oracle-model".into(),
        thinking: "high".into(),
        thinking_display: "detailed".into(),
        speed: "fast".into(),
        verbosity: "high".into(),
    };
    for oracle_settings in [Some(oracle), None] {
        let frame = Frame::State {
            thread: None,
            turn_interrupted: false,
            session: "session-1".into(),
            epoch: "epoch-1".into(),
            opens_block: false,
            working: false,
            settings: main.clone(),
            oracle_settings: oracle_settings.clone(),
            goal: None,
            turn_outcome: None,
            credential_warning: None,
            sub_agents: aj_wire::LiveSubAgents::default(),
            task_notifications: Vec::new(),
            draft_context: None,
        };
        let encoded = serde_json::to_value(frame).unwrap();
        assert_eq!(
            encoded.get("oracle_settings").is_some(),
            oracle_settings.is_some()
        );
        let decoded: DecodedFrame = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), encoded);
        let DecodedFrame::Known(decoded) = decoded else {
            panic!("expected known state");
        };
        let Frame::State {
            settings,
            oracle_settings: actual,
            ..
        } = decoded.value()
        else {
            panic!("expected state");
        };
        assert_eq!(settings, &main);
        assert_eq!(actual, &oracle_settings);
        assert_eq!(serde_json::to_value(decoded.value()).unwrap(), encoded);
    }
}

#[test]
fn agent_settings_without_thinking_display_remain_readable() {
    let settings: AgentSettings = serde_json::from_value(json!({
        "provider": "scripted",
        "model_id": "scripted-model",
        "thinking": "off",
        "speed": "standard",
        "verbosity": "default"
    }))
    .unwrap();
    assert!(settings.thinking_display.is_empty());
    assert!(
        serde_json::to_value(settings)
            .unwrap()
            .get("thinking_display")
            .is_none(),
        "legacy snapshots re-serialize without fabricating a value",
    );
}

#[test]
fn lifecycle_events_without_assignment_ownership_keep_their_wire_shape() {
    for value in [
        json!({"type": "agent_start", "agent_id": "main"}),
        json!({"type": "agent_end", "agent_id": "main", "waiting": false}),
    ] {
        let decoded: DecodedAgentEvent = serde_json::from_value(value.clone()).unwrap();
        assert!(matches!(
            decoded.known(),
            Some(
                AgentEvent::AgentStart {
                    assignment_pending: false,
                    ..
                } | AgentEvent::AgentEnd {
                    assignment_pending: false,
                    ..
                }
            )
        ));
        assert_eq!(serde_json::to_value(decoded).unwrap(), value);
    }
}

#[test]
fn every_agent_event_has_a_pinned_round_trip_fixture() {
    let fixtures = fixture("agent_events")
        .as_array()
        .expect("agent event fixture is an array")
        .clone();
    let actual_types = fixtures
        .iter()
        .map(|value| {
            value["type"]
                .as_str()
                .expect("event type is a string")
                .to_string()
        })
        .collect::<BTreeSet<_>>();
    let expected_types = EVENT_TYPES
        .iter()
        .map(|value| (*value).to_string())
        .collect::<BTreeSet<_>>();
    assert_eq!(actual_types, expected_types);
    assert_eq!(fixtures.len(), EVENT_TYPES.len());

    for expected in fixtures {
        let encoded = serde_json::to_string(&expected).unwrap();
        let decoded: DecodedAgentEvent = serde_json::from_str(&encoded)
            .unwrap_or_else(|error| panic!("failed to decode {expected}: {error}"));
        assert_eq!(serde_json::to_value(&decoded).unwrap(), expected);
        let event = decoded.known().expect("a known event").clone();
        assert_eq!(agent_event_type(&event), expected["type"]);
        let typed = DecodedAgentEvent::from(event.clone());
        assert_eq!(serde_json::to_value(typed).unwrap(), expected);

        // The in-process form is the wire form
        // except that a `MessageUpdate` also carries its partial as `message`.
        let mut in_process = serde_json::to_value(&event).expect("event serializes");
        if let AgentEvent::MessageUpdate { .. } = event {
            let message = in_process
                .as_object_mut()
                .unwrap()
                .remove("message")
                .expect("an in-process MessageUpdate carries its message");
            let mut partial = expected["event"]["partial"].clone();
            partial["role"] = json!("assistant");
            assert_eq!(message, partial);
        }
        assert_eq!(in_process, expected);
    }
}

/// What is stored crosses the wire as its entry. An `event` frame that
/// carries an event standing for one is not folded: it decodes as an
/// event this build does not know, and is forwarded as it came.
#[test]
fn an_event_that_stands_for_an_entry_is_not_a_known_event() {
    let stored = [
        json!({"type": "message_end", "agent_id": "main", "message": {
            "role": "user",
            "content": [{"type": "text", "text": "hello"}],
            "timestamp": 10
        }}),
        json!({"type": "sub_agent_end", "parent": "main", "child": {"sub": 1},
            "report": "done", "conclusion": "completed"}),
        json!({"type": "code_mode_store", "agent_id": "main", "writes": {}}),
        json!({"type": "usage_update", "agent_id": "main", "usage": {
            "accumulated_input": 0, "turn_input": 1,
            "accumulated_output": 0, "turn_output": 1,
            "accumulated_cache_write": 0, "turn_cache_write": 0,
            "accumulated_cache_read": 0, "turn_cache_read": 0
        }}),
    ];
    for event in stored {
        let decoded: DecodedAgentEvent = serde_json::from_value(event.clone()).unwrap();
        assert!(decoded.known().is_none(), "{event} was decoded as known");
        assert_eq!(serde_json::to_value(&decoded).unwrap(), event);
    }
    // The end of a compaction that wrote nothing is announced.
    let canceled = json!({"type": "compaction_end", "agent_id": "main"});
    let decoded: DecodedAgentEvent = serde_json::from_value(canceled).unwrap();
    assert!(matches!(
        decoded.known(),
        Some(AgentEvent::CompactionEnd { .. })
    ));
}

#[test]
fn agent_end_defaults_to_not_waiting_and_round_trips_waiting() {
    let legacy = json!({
        "type": "agent_end",
        "agent_id": "main"
    });
    let decoded: DecodedAgentEvent = serde_json::from_value(legacy.clone()).unwrap();
    assert!(matches!(
        decoded.known(),
        Some(AgentEvent::AgentEnd { waiting: false, .. })
    ));

    let mut expected = legacy;
    expected["waiting"] = json!(true);
    let decoded: DecodedAgentEvent = serde_json::from_value(expected.clone()).unwrap();
    assert!(matches!(
        decoded.known(),
        Some(AgentEvent::AgentEnd { waiting: true, .. })
    ));
    let typed = DecodedAgentEvent::from(decoded.known().unwrap().clone());
    assert_eq!(serde_json::to_value(typed).unwrap(), expected);
}

/// A `MessageUpdate` crosses the wire without its duplicate `message`, and
/// the receiver rebuilds it from `event.partial`.
#[test]
fn message_update_omits_its_duplicate_message_on_the_wire() {
    let mut partial = AssistantMessage::empty();
    partial.content.push(AssistantContent::Text(TextContent {
        text: "streamed so far".into(),
        text_signature: None,
    }));
    let original = AgentEvent::MessageUpdate {
        agent_id: AgentId::Sub(3),
        message: AgentMessage::wire(Message::Assistant(partial.clone())),
        event: AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "far".into(),
            partial,
        },
    };
    let frame = Frame::Event {
        thread: None,
        session: "session-1".into(),
        epoch: "e".into(),
        event: original.clone().into(),
    };

    let encoded = serde_json::to_value(&frame).unwrap();
    assert!(encoded["event"].get("message").is_none(), "{encoded}");
    assert_eq!(
        encoded["event"]["event"]["partial"]["content"][0]["text"],
        "streamed so far"
    );

    let decoded: Frame = serde_json::from_value(encoded).unwrap();
    let Frame::Event { event, .. } = decoded else {
        panic!("an event frame");
    };
    let event = event.known().expect("a known event");
    assert_eq!(
        serde_json::to_value(event).unwrap(),
        serde_json::to_value(&original).unwrap(),
    );
    let AgentEvent::MessageUpdate { message, .. } = event else {
        panic!("a MessageUpdate");
    };
    assert!(matches!(
        message.kind,
        AgentMessageKind::Wire(Message::Assistant(_))
    ));
    assert!(!message.id().is_empty(), "a rebuilt message has an id");
}

#[test]
fn known_agent_event_decode_ignores_extra_fields() {
    let known: AgentEvent = serde_json::from_value(json!({
        "type": "notice",
        "agent_id": "main",
        "text": "hello",
        "added_later": {"anything": true}
    }))
    .expect("known event with an extra field decodes");
    assert!(matches!(known, AgentEvent::Notice { .. }));
}

#[test]
fn unknown_agent_event_is_retained_by_the_wire_wrapper() {
    let expected = json!({
        "type": "future_event",
        "agent_id": "main",
        "future_payload": [1, 2, 3]
    });
    assert!(serde_json::from_value::<AgentEvent>(expected.clone()).is_err());

    let decoded: DecodedAgentEvent =
        serde_json::from_value(expected.clone()).expect("unknown event type decodes");
    let DecodedAgentEvent::Unknown { event_type, raw } = &decoded else {
        panic!("expected unknown event wrapper");
    };
    assert_eq!(event_type, "future_event");
    assert_eq!(serde_json::from_str::<Value>(raw.get()).unwrap(), expected);
    assert_eq!(serde_json::to_value(decoded).unwrap(), expected);
}

#[test]
fn malformed_known_agent_event_is_not_downgraded_to_unknown() {
    let malformed = json!({
        "type": "notice",
        "agent_id": "main"
    });
    assert!(serde_json::from_value::<DecodedAgentEvent>(malformed).is_err());

    for missing_or_invalid_tag in [json!({"text": "hi"}), json!({"type": 1})] {
        assert!(serde_json::from_value::<DecodedAgentEvent>(missing_or_invalid_tag).is_err());
    }
}

#[test]
fn decoded_agent_event_rejects_duplicate_known_fields() {
    for duplicate in [
        r#"{"type":"notice","agent_id":"main","text":"first","text":"last"}"#,
        r#"{"type":"notice","type":"notice","agent_id":"main","text":"hello"}"#,
    ] {
        assert!(serde_json::from_str::<AgentEvent>(duplicate).is_err());
        assert!(serde_json::from_str::<DecodedAgentEvent>(duplicate).is_err());
    }
}

#[test]
fn decoded_agent_event_forwards_known_additions_exactly() {
    assert_decoded_round_trip::<DecodedAgentEvent>(
        r#"{"type":"notice","agent_id":"main","text":"hello","added_later":{"n":18446744073709551616}}"#,
    );
}

#[test]
fn decoded_agent_event_forwards_unknown_numbers_exactly() {
    assert_decoded_round_trip::<DecodedAgentEvent>(
        r#"{"type":"future_event","integer":18446744073709551616}"#,
    );
    assert_decoded_round_trip::<DecodedAgentEvent>(r#"{"type":"future_event","float":1e400}"#);
}

#[test]
fn locally_constructed_known_values_serialize_from_typed_data() {
    let event_json = json!({
        "type": "notice",
        "agent_id": "main",
        "text": "hello"
    });
    let event = serde_json::from_value::<AgentEvent>(event_json.clone()).unwrap();
    let decoded_event = DecodedAgentEvent::from(event);
    let DecodedAgentEvent::Known(event) = &decoded_event else {
        panic!("expected known event");
    };
    assert!(event.raw_json().is_none());
    assert_eq!(serde_json::to_value(decoded_event).unwrap(), event_json);

    let decoded_frame = DecodedFrame::from(Frame::Heartbeat);
    let DecodedFrame::Known(frame) = &decoded_frame else {
        panic!("expected known frame");
    };
    assert!(frame.raw_json().is_none());
    assert_eq!(
        serde_json::to_value(decoded_frame).unwrap(),
        json!({"kind": "heartbeat"})
    );
}

/// Every frame kind is pinned to a fixture on both the paths that write one: the
/// JSON a wire-decoded frame retains and forwards, and the encoder a locally
/// built frame writes from its typed value. That contract is the one
/// `DecodedFrame::session` and `DecodedFrame::rows` read on.
///
/// Only the second reaches `FrameRef`. Re-serializing the decoded frame alone
/// hands back the bytes the fixture was read from, which is identity whatever
/// the encoder does with it.
#[test]
fn every_frame_kind_has_a_pinned_round_trip_fixture() {
    let fixtures = fixture("frames")
        .as_array()
        .expect("frame fixture is an array")
        .clone();
    let mut actual_kinds = BTreeSet::new();

    for expected in fixtures {
        let frame: DecodedFrame = serde_json::from_value(expected.clone())
            .unwrap_or_else(|error| panic!("failed to decode {expected}: {error}"));
        let DecodedFrame::Known(known) = &frame else {
            panic!("expected known frame");
        };
        actual_kinds.insert(frame_kind(known.value()));

        let local = DecodedFrame::from(known.value().clone());
        let DecodedFrame::Known(rebuilt) = &local else {
            panic!("expected known frame");
        };
        assert!(
            rebuilt.raw_json().is_none(),
            "the rebuilt frame retained JSON of its own, so both halves of this \
             test read the same bytes back and neither reaches the encoder: \
             {expected}",
        );
        let written = serde_json::to_value(&local).expect("the rebuilt frame serializes");
        assert_eq!(
            written, expected,
            "this build writes a frame of this kind in a shape the fixture does \
             not pin",
        );
        let forwarded = serde_json::to_value(&frame).expect("frame re-serializes");
        assert_eq!(
            forwarded, expected,
            "a frame decoded from the wire did not forward the bytes it arrived as",
        );
    }

    assert_eq!(
        actual_kinds,
        FRAME_KINDS.iter().copied().collect::<BTreeSet<_>>()
    );
}

const USER_THREAD: ThreadId = ThreadId::from_u128(0x019fd7b5_3ec8_7b11_9e19_3ebae553af42);

#[test]
fn an_open_target_uses_a_full_uuid_or_a_confirmed_draft() {
    use aj_wire::{OpenTargetRequest, OpenTargetResponse};
    let address = br#"{"thread":"019fd7b5-3ec8-7b11-9e19-3ebae553af42"}"#;
    let request = decode_request::<OpenTargetRequest>(address).unwrap();
    assert_eq!(request.thread, Some(USER_THREAD));
    assert_eq!(serde_json::to_vec(&request).unwrap(), address);
    for legacy_or_short in [r#"{"thread":42}"#, r#"{"thread":"e553af42"}"#] {
        assert!(decode_request::<OpenTargetRequest>(legacy_or_short.as_bytes()).is_err());
        assert!(serde_json::from_str::<OpenTargetResponse>(legacy_or_short).is_err());
    }
    assert!(serde_json::from_str::<OpenTargetResponse>("{}").is_err());
    let draft: OpenTargetResponse = serde_json::from_str(r#"{"thread":null}"#).unwrap();
    assert_eq!(draft.thread, None);
}

/// An entries frame carries each entry as the JSON its host's store holds.
/// This crate reads the envelope and leaves the entry alone, so it comes
/// out of a decode and an encode as it went in, whatever is in it.
#[test]
fn an_entries_frame_carries_its_entries_uninterpreted() {
    let mut value = fixture("frames")[0].clone();
    value["thread"] = json!(USER_THREAD);
    // A kind and a field no build knows.
    value["entries"][0]["entry"]["type"] = json!("kind_from_the_future");
    value["entries"][0]["entry"]["added"] = json!({"n": 1.50});
    let frame: DecodedFrame = serde_json::from_value(value.clone()).expect("entries frame decodes");
    assert_eq!(serde_json::to_value(&frame).unwrap(), value);
    let DecodedFrame::Known(frame) = frame else {
        panic!("expected known frame");
    };
    let Frame::Entries { start, entries, .. } = frame.value() else {
        panic!("expected an entries frame");
    };
    assert_eq!(start.as_ref().map(|start| start.shown_from), Some(7));
    let reported = start.as_ref().map(|start| start.sub_usage[&1].input);
    assert_eq!(reported, Some(3));
    assert_eq!(frame.value().durable_seq(), Some(8));
    assert_eq!(frame.value().thread(), Some(USER_THREAD));
    let placed = &entries.entries[0];
    assert_eq!((placed.seq, placed.thread), (7, USER_THREAD));
    // This build cannot read the entry, and holds it all the same.
    assert!(placed.entry.read().is_err());
    let carried = serde_json::to_value(&placed.entry).unwrap();
    assert_eq!(carried, value["entries"][0]["entry"]);
    assert_eq!(entries.threads[1].parent, Some((USER_THREAD, 7)));
    // Built again from the typed value, the entry is still what it was.
    let rebuilt = serde_json::to_value(frame.value()).unwrap();
    assert_eq!(rebuilt["thread"], json!(USER_THREAD));
    assert_eq!(rebuilt["entries"][0]["thread"], json!(USER_THREAD));
    assert_eq!(rebuilt["entries"][0]["entry"]["thread"], "user");
    assert_eq!(rebuilt["threads"], value["threads"]);
    assert_eq!(rebuilt["entries"][0]["entry"], value["entries"][0]["entry"]);
}

/// A page of history is one flat object: its epoch, the page's range and
/// the entries with their threads. Its entries are carried as they came.
#[test]
fn a_history_page_is_one_flat_object_and_carries_its_entries_as_they_came() {
    let frame = &fixture("frames")[0];
    let mut value = json!({
        "epoch": "epoch-1",
        "agent": "main",
        "start": 7,
        "end": 9,
        "usage": frame["start"]["usage"],
        "sub_usage": frame["start"]["sub_usage"],
        "threads": frame["threads"],
        "entries": frame["entries"],
    });
    value["entries"][0]["entry"]["type"] = json!("kind_from_the_future");
    let text = value.to_string();
    let page: aj_wire::HistoryPage = serde_json::from_str(&text).expect("a page decodes");
    assert_eq!(page.epoch, "epoch-1");
    assert_eq!((page.page.start, page.page.end), (7, 9));
    assert_eq!(page.page.sub_usage[&1].input, 3);
    assert_eq!(page.page.entries.threads[1].parent, Some((USER_THREAD, 7)));
    assert!(page.page.entries.entries[1].entry.read().is_ok());
    assert_eq!(serde_json::to_value(&page).unwrap(), value);

    // A sub-agent's page has no usage and may name no thread.
    let bare = json!({"epoch": "e", "agent": {"sub": 1}, "start": 1, "end": 1, "entries": []});
    let page: aj_wire::HistoryPage = serde_json::from_value(bare.clone()).unwrap();
    assert_eq!(serde_json::to_value(&page).unwrap(), bare);
}

#[test]
fn frame_decode_is_forward_compatible() {
    let state: DecodedFrame = serde_json::from_value(json!({
        "kind": "state",
        "session": "session-1",
        "epoch": "epoch-1",
        "working": false,
        "settings": {
            "provider": "scripted",
            "model_id": "scripted-model",
            "thinking": "off",
            "speed": "standard",
            "verbosity": "default"
        },
        "added_later": true
    }))
    .expect("known frame with an extra field decodes");
    let DecodedFrame::Known(state) = state else {
        panic!("expected known state frame");
    };
    assert!(matches!(
        state.value(),
        Frame::State {
            oracle_settings: None,
            goal: None,
            turn_outcome: None,
            credential_warning: None,
            ..
        }
    ));

    let expected = json!({
        "kind": "future_frame",
        "session": "session-1",
        "payload": {"anything": true}
    });
    assert!(serde_json::from_value::<Frame>(expected.clone()).is_err());
    let unknown: DecodedFrame =
        serde_json::from_value(expected.clone()).expect("unknown frame kind decodes");
    let DecodedFrame::Unknown { kind, raw } = &unknown else {
        panic!("expected unknown frame wrapper");
    };
    assert_eq!(kind, "future_frame");
    assert_eq!(serde_json::from_str::<Value>(raw.get()).unwrap(), expected);
    assert_eq!(serde_json::to_value(unknown).unwrap(), expected);
}

#[test]
fn decoded_frame_rejects_duplicate_known_fields() {
    for duplicate in [
        r#"{"kind":"reset","session":"first","session":"last"}"#,
        r#"{"kind":"heartbeat","kind":"heartbeat"}"#,
    ] {
        assert!(serde_json::from_str::<Frame>(duplicate).is_err());
        assert!(serde_json::from_str::<DecodedFrame>(duplicate).is_err());
    }
}

#[test]
fn decoded_frame_forwards_known_additions_exactly() {
    assert_decoded_round_trip::<DecodedFrame>(
        r#"{"kind":"state","session":"session-1","epoch":"epoch-1","working":false,"settings":{"provider":"scripted","model_id":"scripted-model","thinking":"off","speed":"standard","verbosity":"default","future_setting":true},"added_later":{"n":18446744073709551616}}"#,
    );
    assert_decoded_round_trip::<DecodedFrame>(
        r#"{"kind":"event","session":"session-1","epoch":"epoch-1","event":{"type":"notice","agent_id":"main","text":"hello","future_event_field":true},"future_frame_field":true}"#,
    );
}

#[test]
fn decoded_frame_forwards_unknown_numbers_exactly() {
    assert_decoded_round_trip::<DecodedFrame>(
        r#"{"kind":"future_frame","integer":18446744073709551616}"#,
    );
    assert_decoded_round_trip::<DecodedFrame>(r#"{"kind":"future_frame","float":1e400}"#);
}

#[test]
fn decoded_frame_rewrites_known_session_without_losing_additions() {
    let input = r#"{"kind":"state","session":"old","epoch":"e","working":false,"settings":{"provider":"p","model_id":"m","thinking":"off","speed":"standard","verbosity":"default","future_setting":{"huge":1e400}},"future_number":18446744073709551616}"#;
    let before: DecodedFrame = serde_json::from_str(input).unwrap();
    let mut after = before.clone();

    assert!(after.rewrite_session("gateway:old").unwrap());

    assert_rewrote_session(&before, &after, "gateway:old");
    assert_eq!(known_session(&after), Some("gateway:old"));
    // The number literals are the one place byte preservation is the property
    // rather than a coincidence: re-parsing would round 2^64 to a float and
    // reject 1e400 outright.
    let json = serde_json::to_string(&after).unwrap();
    assert!(json.contains("1e400"), "{json}");
    assert!(json.contains("18446744073709551616"), "{json}");
}

#[test]
fn decoded_frame_rewrites_unknown_session_without_parsing_payloads() {
    let input = r#"{"kind":"future_frame","session":"old","future_number":1e400}"#;
    let before: DecodedFrame = serde_json::from_str(input).unwrap();
    let mut after = before.clone();

    assert!(after.rewrite_session("gateway:old").unwrap());

    assert_rewrote_session(&before, &after, "gateway:old");
    let DecodedFrame::Unknown { kind, .. } = &after else {
        panic!("a rewritten unknown frame stays unknown");
    };
    assert_eq!(kind, "future_frame");
    assert!(
        serde_json::to_string(&after).unwrap().contains("1e400"),
        "an unparsed payload keeps its number literals",
    );
}

/// Every frame kind either carries a top-level `session` a gateway rewrites,
/// or is host-scoped and forwarded as is. The partition lives in
/// [`frame_carries_session`], whose match is exhaustive, so a new frame
/// variant does not compile until it says which side it is on.
///
/// The fixtures are fed in pretty-printed so that "left untouched" is a
/// statement with teeth: a frame that went through a re-serialization would
/// come back compacted.
#[test]
fn every_frame_kind_says_whether_its_session_can_be_rewritten() {
    let mut covered = BTreeSet::new();

    for fixture in fixture("frames").as_array().expect("frames are an array") {
        let input = serde_json::to_string_pretty(fixture).unwrap();
        let before: DecodedFrame = serde_json::from_str(&input).unwrap();
        let DecodedFrame::Known(known) = &before else {
            panic!("the pinned fixtures are all known kinds");
        };
        let carries = frame_carries_session(known.value());
        covered.insert(frame_kind(known.value()));
        assert_eq!(
            known.value().session().is_some(),
            carries,
            "Frame::session agrees on the partition: {input}",
        );

        let mut after = before.clone();
        assert_eq!(
            after.rewrite_session("gateway:session-1").unwrap(),
            carries,
            "{input}",
        );
        if carries {
            assert_rewrote_session(&before, &after, "gateway:session-1");
            assert_eq!(known_session(&after), Some("gateway:session-1"));
        } else {
            // A host-scoped frame is not re-serialized at all, so a `list`
            // frame's rows keep the ids a gateway rewrites for itself.
            assert_eq!(serde_json::to_string(&after).unwrap(), input);
        }
    }

    assert_eq!(
        covered,
        FRAME_KINDS.iter().copied().collect::<BTreeSet<_>>(),
        "one fixture per frame kind",
    );
}

/// A frame built in process retains no JSON, so the rewrite goes through its
/// typed value instead. Both paths answer for the same partition, and a
/// host-scoped frame comes back untouched here too.
#[test]
fn a_locally_built_frame_rewrites_through_its_typed_value() {
    let mut covered = BTreeSet::new();

    for frame in local_frames() {
        let before = DecodedFrame::from(frame);
        let DecodedFrame::Known(known) = &before else {
            panic!("a local frame is known");
        };
        assert!(known.raw_json().is_none(), "a local frame retains no JSON");
        let carries = frame_carries_session(known.value());
        covered.insert(frame_kind(known.value()));
        assert_eq!(known.value().session().is_some(), carries);

        let mut after = before.clone();
        let kind = frame_kind(known.value());
        assert_eq!(
            after.rewrite_session("gateway:old").unwrap(),
            carries,
            "{kind}"
        );
        if carries {
            assert_rewrote_session(&before, &after, "gateway:old");
            assert_eq!(known_session(&after), Some("gateway:old"));
        } else {
            assert_eq!(
                serde_json::to_string(&after).unwrap(),
                serde_json::to_string(&before).unwrap(),
                "{kind}",
            );
        }
    }

    assert_eq!(
        covered,
        FRAME_KINDS.iter().copied().collect::<BTreeSet<_>>(),
        "one locally built frame per frame kind",
    );
}

/// An unknown frame with no top-level `session` is host-scoped and forwarded
/// as is. A `session` down in a payload is not the frame's
/// session, and finding one there must not turn the frame into a
/// session-scoped one.
#[test]
fn an_unknown_frame_without_a_top_level_session_is_forwarded_as_is() {
    let input = r#"{
  "kind": "future_frame",
  "host_scoped": true,
  "payload": {"session": "nested", "huge": 1e400}
}"#;
    let mut frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert!(!frame.rewrite_session("gateway:whatever").unwrap());

    assert_eq!(
        serde_json::to_string(&frame).unwrap(),
        input,
        "a declined frame is handed on exactly as it arrived",
    );
}

/// The rewrite reaches the top-level `session` and nothing else. This is what
/// makes it safe on a frame the forwarder does not understand: an event
/// payload may plausibly carry a `session` field of its own, and it has to
/// arrive as the host wrote it.
#[test]
fn the_rewrite_reaches_only_the_top_level_session() {
    let event = r#"{"type":"notice","agent_id":"main","text":"hi","session":"payload-session"}"#;
    let input = format!(r#"{{"kind":"event","session":"old","epoch":"e","event":{event}}}"#);
    let before: DecodedFrame = serde_json::from_str(&input).unwrap();
    let mut after = before.clone();

    assert!(after.rewrite_session("gateway:old").unwrap());

    assert_rewrote_session(&before, &after, "gateway:old");
    assert_eq!(top_level_fields(&after)["event"], event);

    let payload = r#"{"nested":{"session":"deep","huge":1e400}}"#;
    let input = format!(r#"{{"kind":"future_frame","session":"old","payload":{payload}}}"#);
    let before: DecodedFrame = serde_json::from_str(&input).unwrap();
    let mut after = before.clone();

    assert!(after.rewrite_session("gateway:old").unwrap());

    assert_rewrote_session(&before, &after, "gateway:old");
    assert_eq!(top_level_fields(&after)["payload"], payload);
}

/// A duplicate `session` is malformed and refused for a known kind, but an
/// unknown frame is forwarded as it arrived, duplicates included, and a reader
/// downstream may take either occurrence. So every occurrence is rewritten.
#[test]
fn every_top_level_session_occurrence_is_rewritten() {
    let input = r#"{"kind":"future_frame","session":"old","session":"older"}"#;
    let mut frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert!(frame.rewrite_session("gateway:old").unwrap());

    // Counted in the text rather than looked up by key, which is the whole
    // point: a map keyed by name would hide the second occurrence.
    let json = serde_json::to_string(&frame).unwrap();
    assert_eq!(
        json.matches(r#""session":"gateway:old""#).count(),
        2,
        "{json}"
    );
    assert!(!json.contains("older"), "{json}");
}

/// A gateway mints `<host_id>:<session_id>` from two opaque halves,
/// so the replacement goes in as JSON rather than spliced in as text. A
/// control character in an id would otherwise break the line-oriented framing
/// the frame travels in.
#[test]
fn a_session_id_needing_escapes_survives_the_rewrite() {
    let replacement = "h\"o\\st\u{1}\n:sitzplatz\u{2013}1";

    for input in [
        r#"{"kind":"reset","session":"old"}"#,
        r#"{"kind":"future_frame","session":"old"}"#,
    ] {
        let mut frame: DecodedFrame = serde_json::from_str(input).unwrap();

        assert!(frame.rewrite_session(replacement).unwrap());

        let json = serde_json::to_string(&frame).unwrap();
        assert!(!json.contains('\n'), "{json}");
        let value: Value = serde_json::from_str(&json).expect("the rewrite emits valid JSON");
        assert_eq!(value["session"], json!(replacement), "{json}");
        if matches!(frame, DecodedFrame::Known(_)) {
            assert_eq!(known_session(&frame), Some(replacement));
        }
    }
}

/// The key is matched after JSON unescaping, not by looking for `"session"` in
/// the frame's bytes. Pinned because that scan looks like a cheap
/// optimization and is not one.
#[test]
fn the_session_key_is_matched_after_json_unescaping() {
    let input = r#"{"kind":"future_frame","\u0073ession":"old"}"#;
    let mut frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert!(frame.rewrite_session("gateway:old").unwrap());

    assert_eq!(top_level_fields(&frame)["session"], r#""gateway:old""#);
}

/// A gateway rewrites a frame it has already rewritten whenever its own view
/// of the id moves, and it routes on the typed value while forwarding the
/// retained JSON, so the two must not drift apart.
#[test]
fn a_rewritten_frame_can_be_rewritten_again() {
    let input = r#"{"kind":"caught_up","session":"old","epoch":"e","last_seq":3,"tasks":[],"queues":[],"added_later":true}"#;
    let mut frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert!(frame.rewrite_session("first:old").unwrap());
    assert_eq!(known_session(&frame), Some("first:old"));
    let once = frame.clone();
    assert!(frame.rewrite_session("second:old").unwrap());

    assert_rewrote_session(&once, &frame, "second:old");
    assert_eq!(known_session(&frame), Some("second:old"));
    assert_eq!(top_level_fields(&frame)["added_later"], "true");

    let mut local = DecodedFrame::from(Frame::Reset {
        thread: None,
        session: "old".to_string(),
    });
    assert!(local.rewrite_session("first:old").unwrap());
    assert!(local.rewrite_session("second:old").unwrap());
    assert_eq!(known_session(&local), Some("second:old"));
}

/// Rewriting to the id a frame already carries changes nothing that matters.
/// It may still change bytes, because the id is re-emitted the way serde
/// writes a string rather than the way the host spelled it, and forwarding
/// promises only structural equality, not byte identity.
#[test]
fn rewriting_to_the_same_id_changes_nothing_that_matters() {
    let input = r#"{"kind":"future_frame","session":"a\u0062c","huge":1e400}"#;
    let before: DecodedFrame = serde_json::from_str(input).unwrap();
    let mut after = before.clone();

    assert!(after.rewrite_session("abc").unwrap());

    assert_rewrote_session(&before, &after, "abc");
    let spelled = top_level_fields(&before).remove("session").unwrap();
    let rewritten = top_level_fields(&after).remove("session").unwrap();
    assert_eq!(
        serde_json::from_str::<String>(&spelled).unwrap(),
        serde_json::from_str::<String>(&rewritten).unwrap(),
        "the id is the one the frame already carried",
    );
    assert_ne!(spelled, rewritten, "byte identity is not the promise");
}

/// Every frame kind either belongs to a session, which the reader names, or is
/// host-scoped. The reader answers for the partition
/// [`frame_carries_session`] draws, and names the same session the typed
/// [`Frame::session`] does.
#[test]
fn every_frame_kind_says_which_session_it_belongs_to() {
    let mut covered = BTreeSet::new();

    for fixture in fixture("frames").as_array().expect("frames are an array") {
        let input = serde_json::to_string_pretty(fixture).unwrap();
        let frame: DecodedFrame = serde_json::from_str(&input).unwrap();
        let DecodedFrame::Known(known) = &frame else {
            panic!("the pinned fixtures are all known kinds");
        };
        covered.insert(frame_kind(known.value()));

        let session = frame.session().expect("a pinned frame names its session");
        assert_eq!(
            session.is_some(),
            frame_carries_session(known.value()),
            "{input}",
        );
        assert_eq!(session.as_deref(), known.value().session(), "{input}");
    }

    assert_eq!(
        covered,
        FRAME_KINDS.iter().copied().collect::<BTreeSet<_>>(),
        "one fixture per frame kind",
    );
}

/// A frame built in process retains no JSON, so the reader falls back to its
/// typed value, which is the source the rewrite writes into for such a frame.
#[test]
fn a_locally_built_frame_reads_its_session_from_its_typed_value() {
    let mut covered = BTreeSet::new();

    for frame in local_frames() {
        let frame = DecodedFrame::from(frame);
        let DecodedFrame::Known(known) = &frame else {
            panic!("a local frame is known");
        };
        assert!(known.raw_json().is_none(), "a local frame retains no JSON");
        let kind = frame_kind(known.value());
        covered.insert(kind);

        let session = frame.session().expect("a local frame names its session");
        assert_eq!(
            session.is_some(),
            frame_carries_session(known.value()),
            "{kind}",
        );
        assert_eq!(session.as_deref(), known.value().session(), "{kind}");
    }

    assert_eq!(
        covered,
        FRAME_KINDS.iter().copied().collect::<BTreeSet<_>>(),
        "one locally built frame per frame kind",
    );
}

/// An unknown frame has no typed value, so its id comes off the JSON the
/// gateway forwards. Reading it must leave the payload unparsed: a host a
/// version ahead may put number literals in there that no float survives, and
/// a frame that cannot be read is a frame that cannot be namespaced.
#[test]
fn an_unknown_session_scoped_frame_reads_its_id() {
    let input =
        r#"{"kind":"future_frame","session":"session-1","huge":1e400,"big":18446744073709551616}"#;
    let frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert!(matches!(frame, DecodedFrame::Unknown { .. }));
    assert_eq!(frame.session().unwrap().as_deref(), Some("session-1"));
}

/// An unknown frame with no top-level `session` is host-scoped and forwarded as
/// is. A `session` down in its payload is not the frame's, and
/// finding one there must not make a session-scoped frame of it: the gateway
/// would namespace a host-scoped frame and route it to a session that does not
/// exist.
#[test]
fn an_unknown_host_scoped_frame_reads_no_session() {
    let input = r#"{"kind":"future_frame","host_scoped":true,"payload":{"session":"nested","huge":1e400},"rows":[{"session":"row"}]}"#;
    let frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert_eq!(frame.session().unwrap(), None);
}

/// The reader reaches the top-level `session` and nothing else, the field the
/// rewrite replaces. An event payload may plausibly carry a `session` of its
/// own, and a gateway that read that one would namespace the frame with an id
/// its own rewrite never touched.
///
/// The nested occurrence comes first in both fixtures, so taking the first
/// `session` anywhere in the document is not enough to pass.
#[test]
fn the_reader_reaches_only_the_top_level_session() {
    let event = r#"{"type":"notice","agent_id":"main","text":"hi","session":"payload-session"}"#;
    let input = format!(r#"{{"kind":"event","epoch":"e","event":{event},"session":"envelope"}}"#);
    let frame: DecodedFrame = serde_json::from_str(&input).unwrap();

    assert_eq!(frame.session().unwrap().as_deref(), Some("envelope"));

    let input =
        r#"{"kind":"future_frame","nested":{"deep":{"session":"deep"}},"session":"envelope"}"#;
    let frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert_eq!(frame.session().unwrap().as_deref(), Some("envelope"));
}

/// The key is matched after JSON unescaping, not by looking for `"session"` in
/// the frame's bytes. Pinned on the read side too, because that scan looks like
/// a cheap optimization and is not one.
#[test]
fn the_session_key_is_read_after_json_unescaping() {
    let input = r#"{"kind":"future_frame","\u0073ession":"session-1"}"#;
    let frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert_eq!(frame.session().unwrap().as_deref(), Some("session-1"));
}

/// A gateway mints `<host_id>:<session_id>` from two opaque halves,
/// so an id may need JSON escapes. What the rewrite wrote reads back as the id
/// rather than as its spelling, which is what makes the pair usable more than
/// once.
#[test]
fn a_session_id_needing_escapes_reads_back_as_it_was_written() {
    let replacement = "h\"o\\st\u{1}\n:sitzplatz\u{2013}1";

    for input in [
        r#"{"kind":"reset","session":"old"}"#,
        r#"{"kind":"future_frame","session":"old"}"#,
    ] {
        let mut frame: DecodedFrame = serde_json::from_str(input).unwrap();

        assert!(frame.rewrite_session(replacement).unwrap());

        assert_eq!(
            frame.session().unwrap().as_deref(),
            Some(replacement),
            "{input}",
        );
    }

    // A host may spell an id with escapes of its own, which are not part of it.
    let input = r#"{"kind":"future_frame","session":"a\u0062c\n"}"#;
    let frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert_eq!(frame.session().unwrap().as_deref(), Some("abc\n"));
}

/// A duplicate `session` is malformed and refused for a known kind, but an
/// unknown frame is forwarded as it arrived. The reader takes the last
/// occurrence, the one a client that parses the frame into a map reads, so a
/// gateway namespaces by the id its clients see. The rewrite replaces every
/// occurrence, so from then on there is nothing left to choose between.
#[test]
fn a_duplicated_session_reads_the_last_occurrence() {
    let input = r#"{"kind":"future_frame","session":"first","session":"last"}"#;
    let mut frame: DecodedFrame = serde_json::from_str(input).unwrap();

    assert_eq!(frame.session().unwrap().as_deref(), Some("last"));
    assert_eq!(
        serde_json::from_str::<Value>(input).unwrap()["session"],
        json!("last"),
        "the last occurrence is what a map-parsing reader takes",
    );

    assert!(frame.rewrite_session("gateway:last").unwrap());
    assert_eq!(frame.session().unwrap().as_deref(), Some("gateway:last"));
}

/// A top-level `session` no id can be read from is malformed (session ids are
/// strings on the wire) and there is nothing in it to namespace with, so the reader
/// says so rather than guess. `null` counts as present, the way the rewrite
/// counts it and the way an event frame's `seq` must be omitted rather than
/// nulled. A string token whose escapes do not decode counts as present too: a
/// known kind is refused at decode over it, an unknown kind is forwarded because
/// its payload is never parsed, so only the reader is left to object.
///
/// This is the one class of input where the reader does not answer as the
/// rewrite does: the rewrite replaces the field and reports `true`. `None` would
/// be worse than an error here, it would call the frame host-scoped, and a
/// gateway would forward it carrying the host's own id.
#[test]
fn a_session_that_is_not_a_readable_string_is_an_error_rather_than_a_missing_one() {
    for input in [
        r#"{"kind":"future_frame","session":null}"#,
        r#"{"kind":"future_frame","session":42}"#,
        r#"{"kind":"future_frame","session":["session-1"]}"#,
        r#"{"kind":"future_frame","session":{"id":"session-1"}}"#,
        r#"{"kind":"future_frame","session":"\ud800"}"#,
    ] {
        let mut frame: DecodedFrame = serde_json::from_str(input).unwrap();

        assert!(frame.session().is_err(), "{input}");

        // The rewrite takes presence as enough, so the frame is namespaced and
        // reads back afterwards.
        assert!(
            frame.rewrite_session("gateway:session-1").unwrap(),
            "{input}"
        );
        assert_eq!(
            frame.session().unwrap().as_deref(),
            Some("gateway:session-1"),
            "{input}",
        );
    }

    // The same frame under a known kind does not get this far.
    assert!(
        serde_json::from_str::<DecodedFrame>(r#"{"kind":"reset","session":"\ud800"}"#).is_err(),
    );
}

/// The property that makes the reader and the rewrite safe as a pair for a
/// gateway: across every frame either of them may meet, the reader names an id
/// exactly where the rewrite finds a field to replace, and what the rewrite
/// wrote is what the reader reads back.
#[test]
fn the_session_reader_and_the_rewrite_agree_on_every_frame() {
    for fixture in fixture("frames").as_array().expect("frames are an array") {
        let input = serde_json::to_string_pretty(fixture).unwrap();
        assert_reads_what_the_rewrite_writes(&serde_json::from_str(&input).unwrap());
    }

    for frame in local_frames() {
        let frame = DecodedFrame::from(frame);
        assert_reads_what_the_rewrite_writes(&frame);
    }

    for input in FORWARDED_FRAMES {
        assert_reads_what_the_rewrite_writes(&serde_json::from_str(input).unwrap());
    }
}

/// A `list` frame's rows come back as their host wrote them: a
/// gateway re-emits them under its own name, so a field this build has no type
/// for, and a number literal no float survives, have to travel through the read
/// and back out again.
#[test]
fn a_list_frames_rows_are_read_as_their_host_wrote_them() {
    let frame: DecodedFrame = serde_json::from_str(GATEWAY_ROWS).expect("a list frame decodes");

    let rows = frame
        .rows()
        .expect("the rows are readable")
        .expect("a list frame has rows");

    let [live, cold] = &rows[..] else {
        panic!("the fixture carries two rows: {rows:?}");
    };
    assert_eq!(live.get::<String>("id").expect("an id"), Some("s-1".into()));
    assert_eq!(
        serde_json::to_string(live).expect("a row re-serializes"),
        r#"{"id":"s-1","live":true,"working":false,"last_seq":7,"last_activity":"2026-08-03T12:00:00Z","unreachable":false,"preview":{"text":"hello","weight":18446744073709551616}}"#,
        "a row is re-emitted as it arrived, `preview` and its literal included",
    );
    assert_eq!(cold.get::<String>("id").expect("an id"), Some("s-0".into()));
}

/// The three fields a gateway owns on a row it re-emits, edited
/// through the same primitive that rewrites a frame's session: `id` and
/// `unreachable` are replaced where they sit, `host` is added to a plain host's
/// row that has none, and nothing else moves.
#[test]
fn a_row_takes_the_fields_a_gateway_owns_and_keeps_the_rest() {
    let frame: DecodedFrame = serde_json::from_str(GATEWAY_ROWS).expect("a list frame decodes");
    let mut rows = frame.rows().expect("readable").expect("rows");
    let row = &mut rows[0];

    row.set("id", "left:s-1").expect("a string encodes");
    row.set("host", "left").expect("a string encodes");
    row.set("unreachable", &true).expect("a bool encodes");

    assert_eq!(
        serde_json::to_string(row).expect("a row re-serializes"),
        r#"{"id":"left:s-1","live":true,"working":false,"last_seq":7,"last_activity":"2026-08-03T12:00:00Z","unreachable":true,"preview":{"text":"hello","weight":18446744073709551616},"host":"left"}"#,
        "`id` and `unreachable` replaced where they sat, `host` appended, and a \
         payload the gateway never parsed",
    );
    assert_eq!(
        serde_json::from_str::<SessionSummary>(
            &serde_json::to_string(row).expect("a row re-serializes")
        )
        .expect("an edited row still decodes")
        .host
        .as_deref(),
        Some("left"),
    );
}

/// A locally built `list` frame retains no JSON, so its rows come from its typed
/// values, which is the fallback the session reader makes for the same reason.
/// Every other kind has no rows at all, unknown kinds included: a gateway
/// forwards those whole rather than merging them.
#[test]
fn only_a_list_frame_has_rows() {
    let local = DecodedFrame::from(Frame::List {
        sessions: vec![pinned_row()],
        hosts: Vec::new(),
    });
    let rows = local.rows().expect("readable").expect("a list frame");
    assert_eq!(
        rows[0].get::<String>("id").expect("an id"),
        Some("session-0".to_string()),
        "a frame with no retained JSON answers from its typed rows",
    );
    assert_eq!(
        serde_json::from_str::<SessionSummary>(
            &serde_json::to_string(&rows[0]).expect("a row re-serializes")
        )
        .expect("it decodes"),
        pinned_row(),
    );

    for frame in local_frames() {
        let carries_rows = matches!(frame, Frame::List { .. });
        let frame = DecodedFrame::from(frame);
        assert_eq!(
            frame.rows().expect("readable").is_some(),
            carries_rows,
            "{frame:?}",
        );
    }
    for input in FORWARDED_FRAMES {
        let frame: DecodedFrame = serde_json::from_str(input).expect("a frame decodes");
        assert!(
            frame.rows().expect("readable").is_none(),
            "no kind but `list` has rows: {input}",
        );
    }
}

/// The primitive under the row edit and the session rewrite: it names one
/// top-level field and touches nothing else, keys keep the order they arrived
/// in, and a value below the top level is never parsed, so a nested `id` is not
/// a field a gateway owns.
#[test]
fn a_raw_object_edits_the_one_field_it_names() {
    let mut object: RawObject = serde_json::from_str(
        r#"{"id":"s-1","nested":{"id":"inner","huge":1e400},"tag":"fix-auth"}"#,
    )
    .expect("an object");

    assert_eq!(
        object.get::<String>("id").expect("a string"),
        Some("s-1".into())
    );
    assert_eq!(object.get::<String>("absent").expect("no key"), None);
    assert!(
        object.get::<String>("nested").is_err(),
        "a field that is not a string says so rather than reading as absent",
    );

    object.set("id", "left:s-1").expect("a string encodes");
    object.set("unreachable", &false).expect("a bool encodes");
    assert_eq!(
        serde_json::to_string(&object).expect("it re-serializes"),
        r#"{"id":"left:s-1","nested":{"id":"inner","huge":1e400},"tag":"fix-auth","unreachable":false}"#,
        "the named field is replaced where it sat, a new one is appended",
    );
}

/// A duplicated key is malformed and a gateway forwards it all the same, so the
/// read takes the occurrence a reader that parses the object into a map would,
/// and the edit leaves no other occurrence behind for anyone to disagree over.
#[test]
fn a_raw_object_reads_the_last_duplicate_and_replaces_every_one() {
    let mut object: RawObject =
        serde_json::from_str(r#"{"id":"first","live":true,"id":"last"}"#).expect("an object");

    assert_eq!(
        object.get::<String>("id").expect("a string"),
        Some("last".to_string()),
    );

    object.set("id", "left:s-1").expect("a string encodes");
    assert_eq!(
        serde_json::to_string(&object).expect("it re-serializes"),
        r#"{"id":"left:s-1","live":true,"id":"left:s-1"}"#,
    );
}

/// A value built in process has no wire JSON to keep, so it is encoded once and
/// edited from there.
#[test]
fn a_raw_object_can_be_encoded_from_a_typed_value() {
    let mut object = RawObject::encode(&pinned_row()).expect("a row is an object");
    object.set("host", "left").expect("a string encodes");

    let row: SessionSummary =
        serde_json::from_str(&serde_json::to_string(&object).expect("it re-serializes"))
            .expect("it decodes");
    assert_eq!(row.host.as_deref(), Some("left"));
    assert!(
        RawObject::encode(&[1, 2, 3]).is_err(),
        "an array is not an object to edit",
    );
}

/// Two rows are the same when they carry the same fields in the same order with
/// the same text, which is what lets a gateway ask whether its merged directory
/// moved without parsing every row back.
#[test]
fn raw_objects_compare_on_the_text_they_would_emit() {
    let row = |raw: &str| serde_json::from_str::<RawObject>(raw).expect("an object");

    assert_eq!(
        row(r#"{"id":"s-1","live":true}"#),
        row(r#"{"id":"s-1","live":true}"#)
    );
    assert_ne!(
        row(r#"{"id":"s-1","live":true}"#),
        row(r#"{"id":"s-1","live":false}"#)
    );
    assert_ne!(
        row(r#"{"id":"s-1","live":true}"#),
        row(r#"{"live":true,"id":"s-1"}"#),
        "key order is what a re-emitted row keeps, so it counts as a difference",
    );
    assert_ne!(row(r#"{"id":"s-1"}"#), row(r#"{"id":"s-1","live":true}"#));
}

/// A gateway's `list` frame names the hosts it has enrolled alongside the rows.
/// Additive: a plain host's frame carries no such key, and an older
/// peer's frame reads as naming none.
///
/// A host is named by exactly one of `id` and `address`: the id once the gateway
/// has spoken to it, and the address it is enrolled at until then. Which one it
/// is is what tells a client "an empty group labelled by address, no id yet"
/// from "a group whose sessions it can address". A `name` rides on top of
/// either, for the host that reported one.
#[test]
fn a_list_frame_names_the_hosts_a_gateway_enrolled() {
    let frame: DecodedFrame = serde_json::from_value(fixture("frames")[8].clone())
        .expect("the pinned gateway list frame decodes");
    let DecodedFrame::Known(known) = &frame else {
        panic!("a list frame is a known kind");
    };
    let Frame::List { sessions, hosts } = known.value() else {
        panic!("the fixture at that index is the gateway's list frame");
    };
    assert_eq!(sessions[0].host.as_deref(), Some("workstation"));
    let named = vec![
        DirectoryHost {
            id: Some("workstation".to_string()),
            address: None,
            name: Some("~/work/lewitt/aj".to_string()),
            working_directory: Some("/home/lewitt/work/aj".into()),
            unreachable: false,
        },
        DirectoryHost {
            id: Some("laptop".to_string()),
            address: None,
            name: None,
            working_directory: None,
            unreachable: true,
        },
        DirectoryHost {
            id: None,
            address: Some("http://100.64.0.9:6161".to_string()),
            name: None,
            working_directory: None,
            unreachable: true,
        },
    ];
    assert_eq!(
        hosts, &named,
        "a host with no rows here is still named, which is what a client renders \
         an empty group from, and the one this gateway has never spoken to is \
         labelled by its address with nothing in the id position",
    );

    // The encoder, not the retained JSON: a frame built here has none, so this
    // is what pins the shape a gateway writes.
    let written = serde_json::to_value(DecodedFrame::from(Frame::List {
        sessions: sessions.clone(),
        hosts: named,
    }))
    .expect("it serializes");
    assert_eq!(
        written["hosts"],
        fixture("frames")[8]["hosts"],
        "an absent id is an absent key and never a null or an address: {written}",
    );

    let plain = serde_json::to_value(DecodedFrame::from(Frame::List {
        sessions: Vec::new(),
        hosts: Vec::new(),
    }))
    .expect("it serializes");
    assert_eq!(
        plain,
        json!({"kind": "list", "sessions": []}),
        "a plain host names no hosts and writes no key",
    );
    let older: Frame = serde_json::from_value(json!({"kind": "list", "sessions": []}))
        .expect("a frame with no hosts key decodes");
    assert!(matches!(older, Frame::List { hosts, .. } if hosts.is_empty()));

    let older_host: DirectoryHost = serde_json::from_value(json!({
        "id": "workstation",
        "name": "~/work/lewitt/aj",
        "unreachable": false
    }))
    .expect("an older gateway host row without a directory decodes");
    assert_eq!(
        older_host.working_directory, None,
        "an absent additive field is unknown rather than a refusal or a placeholder",
    );
}

/// The directory a gateway composes is one value serving two places: the
/// sessions read and the `list` frames, which is what keeps a client that reads
/// and a client that watches from disagreeing. Its rows travel as
/// their hosts wrote them, and what comes out the other side is what a typed
/// client decodes.
#[test]
fn a_merged_directory_writes_the_read_and_the_frame_from_one_value() {
    let rows: DecodedFrame = serde_json::from_str(GATEWAY_ROWS).expect("a list frame decodes");
    let mut sessions = rows.rows().expect("readable").expect("rows");
    for (index, row) in sessions.iter_mut().enumerate() {
        row.set("id", &format!("left:s-{index}"))
            .expect("a string encodes");
        row.set("host", "left").expect("a string encodes");
    }
    let directory = MergedDirectory {
        sessions,
        hosts: vec![
            DirectoryHost {
                id: Some("left".to_string()),
                address: None,
                name: None,
                working_directory: None,
                unreachable: false,
            },
            DirectoryHost {
                id: Some("right".to_string()),
                address: None,
                name: None,
                working_directory: None,
                unreachable: true,
            },
        ],
    };

    let read = serde_json::to_string(&directory).expect("the read body serializes");
    let frame = serde_json::to_string(&directory.as_frame()).expect("the frame serializes");

    assert_eq!(
        frame,
        format!(r#"{{"kind":"list",{}}}"#, &read[1..read.len() - 1]),
        "the frame is the read body under a kind: {frame}",
    );
    assert!(
        frame.contains(r#""preview":{"text":"hello","weight":18446744073709551616}"#),
        "a field this build has no type for reaches the client whole: {frame}",
    );

    let decoded: DecodedFrame = serde_json::from_str(&frame).expect("a client decodes it");
    let DecodedFrame::Known(known) = &decoded else {
        panic!("it is a list frame");
    };
    let Frame::List { sessions, hosts } = known.value() else {
        panic!("it is a list frame");
    };
    assert_eq!(
        sessions
            .iter()
            .map(|row| (row.id.as_str(), row.host.as_deref()))
            .collect::<Vec<_>>(),
        vec![("left:s-0", Some("left")), ("left:s-1", Some("left"))],
    );
    assert_eq!(hosts, &directory.hosts);
    assert_eq!(
        serde_json::from_str::<SessionList>(&read).expect("the read decodes"),
        SessionList {
            sessions: sessions.clone(),
            hosts: hosts.clone(),
        },
        "and the sessions read decodes into the same rows and hosts",
    );
}

/// A `list` frame with two rows: one from a host a version ahead, carrying a
/// field this build has no type for and a number literal no float survives.
const GATEWAY_ROWS: &str = r#"{"kind":"list","sessions":[{"id":"s-1","live":true,"working":false,"last_seq":7,"last_activity":"2026-08-03T12:00:00Z","unreachable":false,"preview":{"text":"hello","weight":18446744073709551616}},{"id":"s-0","live":false,"working":false,"last_activity":"2026-08-03T11:00:00Z","unreachable":false}]}"#;

/// One typed row, for the paths that have no wire JSON to start from.
fn pinned_row() -> SessionSummary {
    serde_json::from_value(fixture("models")["session_list"]["sessions"][1].clone())
        .expect("the pinned cold row decodes")
}

#[test]
fn an_unknown_event_keeps_its_envelope() {
    let expected = json!({
        "kind": "event",
        "session": "session-1",
        "epoch": "epoch-1",
        "event": {
            "type": "future_event",
            "payload": "retained"
        }
    });

    let decoded: DecodedFrame = serde_json::from_value(expected.clone()).unwrap();
    let DecodedFrame::Known(frame) = &decoded else {
        panic!("expected known event frame");
    };
    let Frame::Event { event, .. } = frame.value() else {
        panic!("expected an event frame with unknown nested event");
    };
    let DecodedAgentEvent::Unknown { event_type, raw } = event else {
        panic!("expected unknown nested event");
    };
    assert_eq!(event_type, "future_event");
    assert_eq!(
        serde_json::from_str::<Value>(raw.get()).unwrap(),
        expected["event"]
    );
    assert_eq!(serde_json::to_value(decoded).unwrap(), expected);
}

#[test]
fn malformed_known_frame_is_not_downgraded_to_unknown() {
    let malformed = json!({
        "kind": "state",
        "session": "session-1",
        "epoch": "epoch-1",
        "working": false
    });
    assert!(serde_json::from_value::<DecodedFrame>(malformed).is_err());

    for missing_or_invalid_tag in [json!({"payload": true}), json!({"kind": 1})] {
        assert!(serde_json::from_value::<DecodedFrame>(missing_or_invalid_tag).is_err());
    }
}

#[test]
fn non_event_wire_models_have_pinned_round_trip_fixtures() {
    let fixtures = fixture("models");

    assert_round_trip::<Hello>(&fixtures["hello"]);
    assert_round_trip::<SessionList>(&fixtures["session_list"]);
    assert_round_trip::<TaskTable>(&fixtures["tasks"]);
    assert_round_trip::<QueueState>(&fixtures["queue"]);
    assert_round_trip::<HostList>(&fixtures["hosts"]);
    assert_round_trip::<ErrorResponse>(&fixtures["error"]);
}

/// The name a host reports for itself is display metadata it may not have: an
/// older host says nothing, and neither does one whose working directory made
/// no legal name. Absent is a key that is not there rather than an empty
/// string, in both directions, so a reader can tell "no name" from "a name
/// that is blank" and fall back to the id for the one case that means it.
#[test]
fn a_hosts_name_is_absent_rather_than_empty() {
    let hello: Hello = serde_json::from_value(fixture("models")["hello"].clone())
        .expect("the pinned hello decodes");
    assert_eq!(hello.name.as_deref(), Some("~/work/project"));
    assert_eq!(
        hello.working_directory.as_deref(),
        Some(std::path::Path::new("/home/dev/work/project")),
        "the pinned name is the one that directory derives",
    );

    let nameless = Hello {
        name: None,
        ..hello.clone()
    };
    let written = serde_json::to_value(&nameless).expect("a nameless hello serializes");
    assert!(
        written.get("name").is_none(),
        "an absent name is an absent key and never a null or an empty string: {written}",
    );
    let older: Hello = serde_json::from_value(written).expect("a hello with no name decodes");
    assert_eq!(older.name, None);
}

/// A field this build has never heard of does not cost the handshake, which
/// is what makes a name additive: it reached older clients as an unknown key
/// before they had a type for it.
#[test]
fn a_hello_from_a_newer_host_still_decodes_with_its_name() {
    let mut newer = fixture("models")["hello"].clone();
    newer["fleet"] = json!({"region": "eu", "weight": 3});

    let decoded: Hello =
        serde_json::from_value(newer).expect("a hello with unknown fields decodes");
    assert_eq!(
        decoded.name.as_deref(),
        Some("~/work/project"),
        "and the fields this build does know arrive intact",
    );
    assert_eq!(decoded.host_id, "host-1");
}

/// What a legal host name is, for every peer that states, republishes or
/// paints one. Blank names nothing, so a caller has one case for "no name"
/// rather than two.
///
/// Control characters are refused rather than trimmed away: a name is painted
/// into a terminal, and the escape that would move its cursor must not
/// survive the trip as a label.
#[test]
fn a_host_name_is_one_trimmed_line_within_the_cap() {
    assert_eq!(
        normalize_host_name("  ~/work/umber/aj  "),
        Ok(Some("~/work/umber/aj".to_string())),
    );
    for blank in ["", "   ", "\t", " \n "] {
        assert_eq!(
            normalize_host_name(blank),
            Ok(None),
            "{blank:?} names nothing",
        );
    }

    assert_eq!(
        normalize_host_name("two\nlines"),
        Err(HostNameError::Control)
    );
    assert_eq!(
        normalize_host_name("\u{1b}[31mred"),
        Err(HostNameError::Control),
        "an escape sequence is not a label",
    );

    assert!(normalize_host_name(&"a".repeat(MAX_HOST_NAME_BYTES)).is_ok());
    assert_eq!(
        normalize_host_name(&"a".repeat(MAX_HOST_NAME_BYTES + 1)),
        Err(HostNameError::TooLong {
            bytes: MAX_HOST_NAME_BYTES + 1,
        }),
    );
    let padded = format!("  {}  ", "a".repeat(MAX_HOST_NAME_BYTES));
    assert!(padded.len() > MAX_HOST_NAME_BYTES);
    assert!(
        normalize_host_name(&padded).is_ok(),
        "the trim happens first, so padding cannot push a legal name over the cap",
    );
    let wide = "é".repeat(MAX_HOST_NAME_BYTES / 2 + 1);
    assert!(
        wide.chars().count() <= MAX_HOST_NAME_BYTES,
        "fits by characters"
    );
    assert!(
        matches!(
            normalize_host_name(&wide),
            Err(HostNameError::TooLong { .. })
        ),
        "but the cap is bytes, which is what the payload costs",
    );
}

/// A directory row carries `last_seq` only when the session is live (spec
/// 6.8). A cold row omits the key entirely rather than reporting a zero a
/// client would read as "nothing here", and its activity stamp, which is the
/// signal it does carry, is required on every row.
#[test]
fn a_directory_row_carries_a_position_only_while_live() {
    let list: SessionList = serde_json::from_value(fixture("models")["session_list"].clone())
        .expect("the pinned session list decodes");
    let [live, cold] = &list.sessions[..] else {
        panic!("the fixture pins one live row and one cold one");
    };
    assert_eq!((live.live, live.last_seq), (true, Some(7)));
    assert_eq!((cold.live, cold.last_seq), (false, None));

    let encoded = serde_json::to_value(&list).expect("the list re-serializes");
    assert!(
        encoded["sessions"][1].get("last_seq").is_none(),
        "a cold row omits the key: {}",
        encoded["sessions"][1],
    );

    let mut stampless = fixture("models")["session_list"]["sessions"][1].clone();
    stampless
        .as_object_mut()
        .expect("a row is an object")
        .remove("last_activity");
    assert!(
        serde_json::from_value::<SessionSummary>(stampless).is_err(),
        "the activity stamp is required on every row",
    );
}

/// A row's tag and host are display metadata a row may simply not have: an
/// untagged session, and a plain host's rows, which are all its own (spec
/// 6.8). Absent is a key that is not there rather than an empty string, in
/// both directions, so a client can tell "no label" from "a label that is
/// blank" and an older peer's row still decodes.
#[test]
fn a_rows_tag_and_host_are_absent_rather_than_empty() {
    let list: SessionList = serde_json::from_value(fixture("models")["session_list"].clone())
        .expect("the pinned session list decodes");
    let [gateway, plain] = &list.sessions[..] else {
        panic!("the fixture pins one row with both fields and one with neither");
    };
    assert_eq!(gateway.tag.as_deref(), Some("fix-auth"));
    assert_eq!(gateway.host.as_deref(), Some("workstation"));
    assert_eq!((plain.tag.as_deref(), plain.host.as_deref()), (None, None));

    let row = SessionSummary {
        other_project: false,
        threads: Vec::new(),
        id: "session-2".to_string(),
        live: false,
        working: false,
        last_seq: None,
        last_activity: gateway.last_activity,
        tag: None,
        host: None,
        unreachable: false,
        archived: false,
    };
    let encoded = serde_json::to_value(&row).expect("the row serializes");
    assert!(
        encoded.get("tag").is_none() && encoded.get("host").is_none(),
        "an untagged row on a plain host emits neither key: {encoded}",
    );
    assert_eq!(
        serde_json::from_value::<SessionSummary>(encoded).expect("it decodes again"),
        row,
        "and a row lacking both keys reads back as carrying neither",
    );

    let labelled = SessionSummary {
        tag: Some("fix-auth".to_string()),
        host: Some("workstation".to_string()),
        ..row
    };
    let encoded = serde_json::to_value(&labelled).expect("the row serializes");
    assert_eq!(encoded["tag"], json!("fix-auth"));
    assert_eq!(encoded["host"], json!("workstation"));
    assert_eq!(
        serde_json::from_value::<SessionSummary>(encoded).expect("it decodes again"),
        labelled,
    );
}

#[test]
fn project_scope_is_optional_on_directory_rows() {
    let local = pinned_row();
    assert!(!local.other_project);
    assert!(
        serde_json::to_value(&local)
            .unwrap()
            .get("other_project")
            .is_none()
    );
    let foreign = SessionSummary {
        other_project: true,
        ..local
    };
    let encoded = serde_json::to_value(&foreign).unwrap();
    assert_eq!(encoded["other_project"], json!(true));
    assert_eq!(
        serde_json::from_value::<SessionSummary>(encoded).unwrap(),
        foreign
    );
}

/// A row says it is archived only when it is, and a row that says nothing is
/// not: absent reads as unarchived, which is what every row an older host
/// wrote says, and what keeps the key off the great majority of rows (spec
/// 6.10).
///
/// The bit is orthogonal to liveness. The fixture's archived row is the live
/// one deliberately: archiving a session that is up and working is allowed and
/// changes nothing but this field.
#[test]
fn an_archived_row_says_so_and_an_unarchived_one_stays_silent() {
    let list: SessionList = serde_json::from_value(fixture("models")["session_list"].clone())
        .expect("the pinned session list decodes");
    let [archived, plain] = &list.sessions[..] else {
        panic!("the fixture pins one archived row and one that is not");
    };
    assert_eq!((archived.archived, archived.live), (true, true));
    assert!(!plain.archived, "a row with no key is not archived");

    let row = SessionSummary {
        archived: false,
        ..pinned_row()
    };
    let encoded = serde_json::to_value(&row).expect("the row serializes");
    assert!(
        encoded.get("archived").is_none(),
        "an unarchived row emits no key: {encoded}",
    );
    assert_eq!(
        serde_json::from_value::<SessionSummary>(encoded).expect("it decodes again"),
        row,
        "and a row lacking the key reads back as unarchived",
    );

    let put_away = SessionSummary {
        archived: true,
        ..row
    };
    let encoded = serde_json::to_value(&put_away).expect("the row serializes");
    assert_eq!(encoded["archived"], json!(true));
    assert_eq!(
        serde_json::from_value::<SessionSummary>(encoded).expect("it decodes again"),
        put_away,
    );
}

/// The archive command's body: one bool, where `false` unarchives, so a
/// client needs no second route to put a session back. A blank body is the
/// same request, which is what the server's `{}` default reads it as.
#[test]
fn an_archive_request_carries_one_bool_and_defaults_to_unarchiving() {
    assert_eq!(
        serde_json::to_value(ArchiveRequest { archived: true }).unwrap(),
        json!({"archived": true}),
    );
    assert_eq!(
        decode_request::<ArchiveRequest>(b"{}").unwrap(),
        ArchiveRequest::default(),
    );
    assert!(!ArchiveRequest::default().archived);
    assert!(
        decode_request::<ArchiveRequest>(br#"{"archived":false,"extra":1}"#).is_err(),
        "a closed command cannot silently unarchive after dropping intent",
    );
}

/// The enrollment request: one address and nothing else, which is all an
/// operator hands a gateway. An address is required, because a
/// gateway cannot dial what it was not told.
#[test]
fn an_enrollment_request_carries_one_address() {
    assert_eq!(
        serde_json::to_value(EnrollHostRequest {
            address: "100.64.0.2:6161".to_string(),
        })
        .unwrap(),
        json!({"address": "100.64.0.2:6161"}),
    );
    assert_eq!(
        decode_request::<EnrollHostRequest>(br#"{"address":"http://100.64.0.2:6161"}"#)
            .expect("the known enrollment schema decodes")
            .address,
        "http://100.64.0.2:6161",
    );
    assert!(
        decode_request::<EnrollHostRequest>(br#"{"address":"host:6161","added_later":1}"#).is_err(),
        "gateway-owned enrollment is a closed command",
    );
    assert!(
        decode_request::<EnrollHostRequest>(b"{}").is_err(),
        "a gateway cannot dial an address it was never given",
    );
}

/// An enrolled-host row says only what the gateway knows: a host that has
/// never answered has no id to report, and one whose connection is up has no
/// failure to report. Both are absent keys rather than empty
/// strings, in both directions, so a client can tell "not known" from "known
/// to be blank" and an older gateway's row still decodes.
#[test]
fn an_enrolled_host_row_reports_an_id_and_an_error_only_when_it_has_one() {
    let hosts: HostList = serde_json::from_value(fixture("models")["hosts"].clone())
        .expect("the pinned host list decodes");
    let [dynamic, configured] = &hosts.hosts[..] else {
        panic!("the fixture pins one dynamic row and one configured one");
    };
    assert_eq!(
        (dynamic.id.as_deref(), dynamic.source, dynamic.connected),
        (Some("workstation"), HostSource::Dynamic, true),
    );
    assert_eq!(dynamic.error, None, "a host that is up reports no failure");
    assert_eq!(
        (
            configured.id.as_deref(),
            configured.source,
            configured.connected,
        ),
        (None, HostSource::Config, false),
        "a configured host that has never answered cannot be given an id",
    );
    assert_eq!(configured.error.as_deref(), Some("connection refused"));

    let encoded = serde_json::to_value(&hosts).expect("the list re-serializes");
    assert!(
        encoded["hosts"][1].get("id").is_none(),
        "an unanswered host omits the key: {}",
        encoded["hosts"][1],
    );
    assert!(
        encoded["hosts"][0].get("error").is_none(),
        "a connected host omits the key: {}",
        encoded["hosts"][0],
    );
    assert_eq!(
        (
            &encoded["hosts"][0]["source"],
            &encoded["hosts"][1]["source"],
        ),
        (&json!("dynamic"), &json!("config")),
        "where an enrollment came from is one snake_case token",
    );

    let row = HostSummary {
        id: None,
        address: "http://100.64.0.9:6161".to_string(),
        source: HostSource::Config,
        connected: false,
        sessions: 0,
        error: None,
    };
    let encoded = serde_json::to_value(&row).expect("the row serializes");
    assert!(
        encoded.get("id").is_none() && encoded.get("error").is_none(),
        "a host nothing is known about yet emits neither key: {encoded}",
    );
    assert_eq!(
        serde_json::from_value::<HostSummary>(encoded).expect("it decodes again"),
        row,
        "and a row lacking both keys reads back as carrying neither",
    );

    let known = HostSummary {
        id: Some("workstation".to_string()),
        error: Some("connection refused".to_string()),
        ..row
    };
    let mut encoded = serde_json::to_value(&known).expect("the row serializes");
    assert_eq!(encoded["id"], json!("workstation"));
    assert_eq!(encoded["error"], json!("connection refused"));
    encoded["added_later"] = json!(true);
    assert_eq!(
        serde_json::from_value::<HostSummary>(encoded)
            .expect("a newer gateway's row decodes, unknown fields are ignored"),
        known,
    );
}

/// The tag command's body: one string, where blank means clear, so
/// a client needs no second route to remove a label. A blank body is the same
/// request, which is what the server's `{}` default reads it as.
#[test]
fn a_tag_request_carries_one_string_and_defaults_to_clearing() {
    assert_eq!(
        serde_json::to_value(TagRequest {
            tag: "fix-auth".to_string(),
        })
        .unwrap(),
        json!({"tag": "fix-auth"}),
    );
    assert_eq!(
        serde_json::from_value::<TagRequest>(json!({})).unwrap(),
        TagRequest::default(),
    );
    assert_eq!(TagRequest::default().tag, "");

    // A creator can name one up front, and leaving it out is untagged.
    let create = CreateSessionRequest {
        tag: Some("fix-auth".to_string()),
        ..CreateSessionRequest::default()
    };
    let encoded = serde_json::to_value(&create).unwrap();
    assert_eq!(encoded, json!({"tag": "fix-auth"}));
    assert_eq!(
        serde_json::from_value::<CreateSessionRequest>(encoded)
            .unwrap()
            .tag,
        create.tag,
    );
    assert_eq!(
        serde_json::from_value::<CreateSessionRequest>(json!({}))
            .unwrap()
            .tag,
        None,
    );
}

/// The error frame is the error envelope with a session on it: the same
/// `code` and `message` an error body carries. Additive fields ride along, and
/// a client that does not know a `code` renders its `message`.
#[test]
fn an_error_frame_carries_the_envelope() {
    let refusal = Frame::Error {
        thread: None,
        session: "session-1".to_string(),
        code: "unknown_session".to_string(),
        message: "unknown session session-1".to_string(),
    };
    let encoded = serde_json::to_value(&refusal).expect("the frame serializes");
    assert_eq!(
        encoded,
        json!({
            "kind": "error",
            "session": "session-1",
            "code": "unknown_session",
            "message": "unknown session session-1",
        }),
    );

    let scoped: Frame = serde_json::from_value(json!({
        "kind": "error",
        "session": "session-1",
        "code": "stale_branch",
        "message": "that thread is gone",
        "added_later": {"entry": "entry-7"},
    }))
    .expect("a newer peer's error frame decodes");
    let Frame::Error {
        thread: _,
        session,
        code,
        message,
    } = &scoped
    else {
        panic!("expected an error frame, got {scoped:?}");
    };
    assert_eq!(session, "session-1");
    assert_eq!(
        (code.as_str(), message.as_str()),
        ("stale_branch", "that thread is gone"),
        "an unknown code decodes and carries its own sentence",
    );

    for missing in [
        json!({"kind": "error", "session": "session-1", "message": "no code"}),
        json!({"kind": "error", "session": "session-1", "code": "no_message"}),
        json!({"kind": "error", "code": "no_session", "message": "no session"}),
    ] {
        assert!(
            serde_json::from_value::<Frame>(missing.clone()).is_err(),
            "an error frame names a session, a code and a message: {missing}",
        );
    }
}

/// A cursor's `<epoch>:<seq>` encoding round-trips, and the shapes that
/// are not one are refused rather than guessed at.
#[test]
fn a_cursor_round_trips_through_its_wire_encoding() {
    let cursor = Cursor {
        epoch: "0f1e2d3c".to_string(),
        seq: 42,
    };
    assert_eq!(cursor.to_string(), "0f1e2d3c:42");
    assert_eq!("0f1e2d3c:42".parse::<Cursor>(), Ok(cursor));

    // The epoch is opaque to whoever echoes it back, so a colon inside it
    // survives the round trip.
    let colons = Cursor {
        epoch: "a:b".to_string(),
        seq: 7,
    };
    assert_eq!(colons.to_string().parse::<Cursor>(), Ok(colons));

    for malformed in ["", "epoch", "epoch:", ":7", "epoch:-1", "epoch:x"] {
        assert!(
            malformed.parse::<Cursor>().is_err(),
            "{malformed:?} is not a cursor",
        );
    }
}

fn assert_round_trip<T>(expected: &Value)
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let decoded: T = serde_json::from_value(expected.clone())
        .unwrap_or_else(|error| panic!("failed to decode {expected}: {error}"));
    let actual = serde_json::to_value(decoded).expect("model re-serializes");
    assert_eq!(actual, *expected);
}

fn assert_decoded_round_trip<T>(expected: &str)
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let decoded: T = serde_json::from_str(expected)
        .unwrap_or_else(|error| panic!("failed to decode {expected}: {error}"));
    let actual = serde_json::to_string(&decoded).expect("value re-serializes");
    assert_eq!(actual, expected);
}

fn agent_event_type(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentStart { .. } => "agent_start",
        AgentEvent::AgentEnd { .. } => "agent_end",
        AgentEvent::MessageStart { .. } => "message_start",
        AgentEvent::MessageUpdate { .. } => "message_update",
        AgentEvent::ToolExecutionStart { .. } => "tool_execution_start",
        AgentEvent::ToolExecutionUpdate { .. } => "tool_execution_update",
        AgentEvent::ToolExecutionEnd { .. } => "tool_execution_end",
        AgentEvent::TaskStart { .. } => "task_start",
        AgentEvent::TaskEnd { .. } => "task_end",
        AgentEvent::Notice { .. } => "notice",
        AgentEvent::Warning { .. } => "warning",
        AgentEvent::Error { .. } => "error",
        AgentEvent::StreamRetry { .. } => "stream_retry",
        AgentEvent::CompactionStart { .. } => "compaction_start",
        AgentEvent::CompactionProgress { .. } => "compaction_progress",
        AgentEvent::CompactionEnd { .. } => "compaction_end",
        AgentEvent::QueueUpdate { .. } => "queue_update",
    }
}

fn frame_kind(frame: &Frame) -> &'static str {
    match frame {
        Frame::Event { .. } => "event",
        Frame::Entries { .. } => "entries",
        Frame::State { .. } => "state",
        Frame::CaughtUp { .. } => "caught_up",
        Frame::List { .. } => "list",
        Frame::Error { .. } => "error",
        Frame::Reset { .. } => "reset",
        Frame::Heartbeat => "heartbeat",
    }
}

/// Whether a frame kind carries the top-level `session` a gateway rewrites,
/// stated here rather than read off the library so that the two
/// can be held against each other.
///
/// The match is exhaustive on purpose. A new frame variant does not compile
/// until it declares which side of the rewrite it is on.
fn frame_carries_session(frame: &Frame) -> bool {
    match frame {
        Frame::Event { .. }
        | Frame::Entries { .. }
        | Frame::State { .. }
        | Frame::CaughtUp { .. }
        | Frame::Error { .. }
        | Frame::Reset { .. } => true,
        Frame::List { .. } | Frame::Heartbeat => false,
    }
}

/// One frame per variant, built in process, so none of them retains any JSON.
fn local_frames() -> Vec<Frame> {
    let notice: AgentEvent = serde_json::from_value(json!({
        "type": "notice",
        "agent_id": "main",
        "text": "hello"
    }))
    .expect("the notice event decodes");
    vec![
        Frame::Event {
            thread: None,
            session: "old".to_string(),
            epoch: "epoch-1".to_string(),
            event: DecodedAgentEvent::from(notice),
        },
        Frame::Entries {
            thread: None,
            session: "old".to_string(),
            epoch: "epoch-1".to_string(),
            start: None,
            entries: Default::default(),
        },
        Frame::State {
            thread: None,
            turn_interrupted: false,
            session: "old".to_string(),
            epoch: "epoch-1".to_string(),
            opens_block: false,
            working: true,
            settings: AgentSettings {
                context_window: 0,
                provider: "scripted".to_string(),
                model_id: "scripted-model".to_string(),
                thinking: "off".to_string(),
                thinking_display: "default".to_string(),
                speed: "standard".to_string(),
                verbosity: "default".to_string(),
            },
            oracle_settings: None,
            goal: None,
            turn_outcome: None,
            credential_warning: None,
            sub_agents: aj_wire::LiveSubAgents::default(),
            task_notifications: Vec::new(),
            draft_context: None,
        },
        Frame::CaughtUp {
            thread: None,
            session: "old".to_string(),
            epoch: "epoch-1".to_string(),
            last_seq: 7,
            tasks: Default::default(),
            queues: Default::default(),
        },
        Frame::List {
            sessions: Vec::new(),
            hosts: Vec::new(),
        },
        Frame::Error {
            thread: None,
            session: "old".to_string(),
            code: "unknown_session".to_string(),
            message: "unknown session old".to_string(),
        },
        Frame::Reset {
            thread: None,
            session: "old".to_string(),
        },
        Frame::Heartbeat,
    ]
}

#[test]
fn thread_identity_survives_serialization_and_gateway_namespacing() {
    for mut frame in local_frames() {
        let scoped = frame_carries_session(&frame);
        frame.set_thread(USER_THREAD);
        assert_eq!(frame.thread(), scoped.then_some(USER_THREAD));
        let value = serde_json::to_value(&frame).unwrap();
        assert!(value.get("branch").is_none());
        assert_eq!(value.get("thread"), scoped.then_some(&json!(USER_THREAD)));
        let json = serde_json::to_string(&frame).unwrap();
        let decoded: Frame = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.address(), frame.address());

        let mut forwarded: DecodedFrame = serde_json::from_str(&json).unwrap();
        assert_eq!(forwarded.thread().unwrap(), scoped.then_some(USER_THREAD));
        let before = forwarded.clone();
        assert_eq!(forwarded.rewrite_session("host:old").unwrap(), scoped);
        assert_eq!(forwarded.thread().unwrap(), scoped.then_some(USER_THREAD));
        if scoped {
            assert_rewrote_session(&before, &forwarded, "host:old");
        }
    }

    let mut future: DecodedFrame = serde_json::from_str(
        r#"{"kind":"future_frame","session":"s","thread":"019fd7b5-3ec8-7b11-9e19-3ebae553af42","payload":{"thread":8}}"#,
    )
    .unwrap();
    assert_eq!(future.thread().unwrap(), Some(USER_THREAD));
    let before = future.clone();
    future.rewrite_session("host:s").unwrap();
    assert_rewrote_session(&before, &future, "host:s");
    assert_eq!(future.thread().unwrap(), Some(USER_THREAD));
}

/// The session a known frame's typed value reports, which is what a gateway
/// routes on while the retained JSON is what it forwards.
fn known_session(frame: &DecodedFrame) -> Option<&str> {
    let DecodedFrame::Known(known) = frame else {
        panic!("expected a known frame");
    };
    known.value().session()
}

/// The top-level fields of the JSON a frame forwards, keyed by name, each
/// value kept as the exact text that was emitted.
///
/// This is the comparison forwarding is held to: top-level key order is not
/// significant, and everything below the top level travels verbatim, which is
/// what re-emitting a frame unchanged means for a forwarder that does not
/// understand it. Decoding into [`Value`] would be weaker, it rounds a number
/// literal an unknown payload may carry and refuses `1e400` outright. It also
/// keeps only one of a duplicated key, so a test about duplicates works on the
/// text instead.
fn top_level_fields(frame: &DecodedFrame) -> BTreeMap<String, String> {
    let json = serde_json::to_string(frame).expect("a frame serializes");
    serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(&json)
        .expect("a frame is a JSON object")
        .into_iter()
        .map(|(key, value)| (key, value.get().to_string()))
        .collect()
}

/// Asserts a rewrite moved the top-level `session` to `replacement` and left
/// every other top-level field exactly as it was.
fn assert_rewrote_session(before: &DecodedFrame, after: &DecodedFrame, replacement: &str) {
    let mut expected = top_level_fields(before);
    let previous = expected.insert(
        "session".to_string(),
        serde_json::to_string(replacement).expect("a session id is a JSON string"),
    );
    assert!(previous.is_some(), "the frame carried a top-level session");
    assert_eq!(top_level_fields(after), expected);
}

/// Asserts the reader and the rewrite answer for the same field: an id comes
/// back exactly when the rewrite finds one to replace, and reading the
/// rewritten frame gives the id that went in.
fn assert_reads_what_the_rewrite_writes(frame: &DecodedFrame) {
    let json = serde_json::to_string(frame).expect("a frame serializes");
    let read = frame
        .session()
        .expect("a well-formed frame reads its session");

    let mut rewritten = frame.clone();
    let carries = rewritten
        .rewrite_session("gateway:new")
        .expect("the rewrite runs");
    assert_eq!(read.is_some(), carries, "{json}");

    let expected = carries.then_some("gateway:new");
    assert_eq!(
        rewritten
            .session()
            .expect("a rewritten frame reads its session")
            .as_deref(),
        expected,
        "{json}",
    );
}

#[test]
fn environment_requests_distinguish_empty_values_from_removal() {
    for value in [
        Some("secret=value\nnext".to_string()),
        Some(String::new()),
        None,
    ] {
        let request = EnvRequest {
            key: "TOKEN".to_string(),
            value: value.clone(),
        };
        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded, json!({"key": "TOKEN", "value": value}));
        assert_eq!(
            decode_request::<EnvRequest>(&serde_json::to_vec(&encoded).unwrap()).unwrap(),
            request
        );
    }
    assert_eq!(
        decode_request::<EnvRequest>(br#"{"key":"TOKEN"}"#)
            .unwrap()
            .value,
        None
    );
    for body in [
        json!({"key": "TOKEN", "value": "new", "agent": "main"}),
        json!({"key": "TOKEN", "vaule": "new"}),
        json!({"key": "TOKEN", "value": 3}),
        json!({"value": "new"}),
    ] {
        assert!(
            decode_request::<EnvRequest>(&serde_json::to_vec(&body).unwrap()).is_err(),
            "{body}"
        );
    }
}

#[test]
fn fork_changes_round_trip_and_preserve_removals() {
    let body = br#"{"at":{"before":"message"},"start":{"kind":"prompt","input":{"text":"first"}},"changes":{"settings":{"speed":"fast"},"accounts":{"anthropic":"","openai":null}}}"#;
    let request = decode_request::<ForkRequest>(body).unwrap();
    assert!(!request.changes.is_empty());
    assert_eq!(request.changes.accounts["openai"], None);
    assert_eq!(request.changes.accounts["anthropic"], Some(String::new()));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        serde_json::from_slice::<Value>(body).unwrap()
    );
    assert_public_request_round_trip(request);
    let empty =
        decode_request::<ForkRequest>(br#"{"at":{"entry":"e"},"start":{"kind":"prompt","input":{"text":"first"}},"changes":{"settings":{},"accounts":{}}}"#)
            .unwrap();
    assert!(empty.changes.is_empty());
    assert_eq!(
        serde_json::to_value(empty).unwrap(),
        json!({"at":{"entry":"e"},"start":{"kind":"prompt","input":{"text":"first"}}})
    );
}

#[test]
fn fork_changes_schema_is_closed_at_each_settings_boundary() {
    for body in [
        json!({"at":{"entry":"e"},"start":{"kind":"prompt","input":{"text":"first"}}, "changes":{"future":true}}),
        json!({"at":{"entry":"e"},"start":{"kind":"prompt","input":{"text":"first"}}, "changes":{"settings":{"future":true}}}),
        json!({"at":{"entry":"e"},"start":{"kind":"prompt","input":{"text":"first"}}, "changes":{"settings":{"model":{"api":"test","name":"model","future":true}}}}),
        // A fork carries no environment change.
        json!({"at":{"entry":"e"},"start":{"kind":"prompt","input":{"text":"first"}}, "changes":{"env":{"KEY":"value"}}}),
        json!({"at":{"entry":"e"},"start":{"kind":"prompt","input":{"text":"first"}}, "changes":{"accounts":{"provider":false}}}),
    ] {
        assert!(
            decode_request::<ForkRequest>(&serde_json::to_vec(&body).unwrap()).is_err(),
            "{body}"
        );
        assert!(serde_json::from_value::<ForkRequest>(body).is_err());
    }
}

#[test]
fn goal_request_is_strict_and_state_round_trips_goal() {
    use aj_agent::goal::{Goal, GoalStatus};
    for body in [
        r#"{"action":{"op":"get"},"extra":true}"#,
        r#"{"action":{"op":"get","extra":true}}"#,
        r#"{"action":{"op":"create","objective":"x","time_budget":10}}"#,
        r#"{"action":{"op":"set_budget","token_budget":5,"extra":true}}"#,
        r#"{"action":{"op":"replace","objective":"x"},"expected_goal_id":5}"#,
    ] {
        assert!(
            aj_wire::decode_request::<aj_wire::GoalRequest>(body.as_bytes()).is_err(),
            "{body}"
        );
    }
    for action in [
        json!({"op":"set_budget", "token_budget":null}),
        json!({"op":"set_budget", "token_budget":500}),
        json!({"op":"replace", "objective":"new work", "token_budget":500}),
        json!({"op":"edit", "objective":"revised work"}),
    ] {
        let body = json!({"action":action, "expected_goal_id":"viewed-goal"});
        let request =
            aj_wire::decode_request::<aj_wire::GoalRequest>(body.to_string().as_bytes()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), body);
    }
    let goal = Goal {
        id: "g".into(),
        objective: "finish".into(),
        status: GoalStatus::Paused,
        token_budget: Some(100),
        tokens_used: 25,
        time_used_seconds: 2,
    };
    let mut value = json!({
        "kind": "state", "session": "s", "epoch": "e", "working": false,
        "settings": {"provider":"scripted", "model_id":"m", "thinking":"off", "speed":"standard", "verbosity":"default"}
    });
    assert!(matches!(
        serde_json::from_value::<Frame>(value.clone()).unwrap(),
        Frame::State { goal: None, .. }
    ));
    value["goal"] = serde_json::to_value(&goal).unwrap();
    let frame: Frame = serde_json::from_value(value).unwrap();
    assert!(matches!(&frame, Frame::State { goal: Some(actual), .. } if actual == &goal));
    assert_eq!(
        serde_json::to_value(frame).unwrap()["goal"],
        serde_json::to_value(goal).unwrap()
    );
}
