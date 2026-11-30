//! Reopen a parent with the receipt of a writable helper whose last edit is uncertain.
use super::*;
use crate::{
    provider::{
        native,
        request::{Advertisement, Descriptor, Epoch, Request},
    },
    session::codec_v1::save_response,
    tools::{delegation::START, registry::Outcome},
};

#[test]
fn replayed_child_write_needs_explicit_recovery_before_parent_dispatch() {
    let launch = Invocation {
        operation: "run:op:1".into(),
        call: "launch".into(),
        name: START.into(),
        revision: "ansa_start_agent_v1".into(),
        arguments: Json::parse(r#"{"paths":["file"]}"#).unwrap(),
    };
    let edit = Invocation {
        operation: "run:op:2".into(),
        call: "edit".into(),
        name: "edit_file".into(),
        revision: "fixture-edit".into(),
        arguments: Json::parse(r#"{"path":"file"}"#).unwrap(),
    };
    let tools = Advertisement {
        revision: "tools".into(),
        descriptors: [&launch, &edit]
            .iter()
            .map(|i| Descriptor {
                name: i.name.clone(),
                description: "Fixture tool".into(),
                revision: i.revision.clone(),
                schema: Json::parse(r#"{"type":"object"}"#).unwrap(),
            })
            .collect(),
    };
    let request = Request::new(
        crate::frontend::app::binding(),
        Epoch {
            id: "epoch".into(),
            instructions: "Fixture".into(),
            exact_state: Json::parse("{}").unwrap(),
        },
        tools.clone(),
        vec![],
    )
    .unwrap();
    let initial = State::new("session".into(), request, tools);
    let request = initial.request_for("Check", AgentMode::Basic).unwrap();
    let calls: Vec<_> = [&launch,&edit].iter().map(|i| serde_json::json!({
        "type":"function_call","id":format!("item-{}",i.call),"call_id":i.call,"namespace":"omh",
        "name":i.name,"arguments":i.arguments.dump(),"status":"completed"
    })).collect();
    let response = native::load(
        &Json::object(vec![
            ("request", request.save().unwrap()),
            ("id", Json::string("response").unwrap()),
            (
                "model",
                Json::string(&request.binding.returned_model).unwrap(),
            ),
            (
                "items",
                Json::parse(&serde_json::json!(calls).to_string()).unwrap(),
            ),
        ])
        .unwrap(),
    )
    .unwrap();
    let event = |kind: &str| {
        Json::parse(&serde_json::json!({"kind":kind, "turn":"turn"}).to_string()).unwrap()
    };
    let launched = outcome(
        &launch,
        Outcome::succeeded(r#"{"status":"started","agent_id":"child"}"#.into()),
    );
    let events = vec![
        initial.initialization().unwrap(),
        Json::parse(r#"{"kind":"accepted","command":"submit","turn":"turn","request":"request_1","request_number":1,"text":"Check","mode":"basic","operation_run":"run","compact":false}"#).unwrap().with("next",request.save().unwrap()).unwrap(),
        event("response").with("response",save_response(&response).unwrap()).unwrap(),
        event("intent").with("invocation",launch.save().unwrap()).unwrap(),
        event("outcome").with("result",launched.save().unwrap()).unwrap(),
        event("intent").with("invocation",edit.save().unwrap()).unwrap(),
    ];
    let mut parent = initial.clone();
    for event in &events {
        parent.apply(event).unwrap()
    }
    assert!(parent.turn.as_ref().unwrap().unread_helpers.is_empty());
    let observed: InspectWriter = Arc::new(|id, origin, _| {
        assert_eq!((id, origin), ("child", "run:op:1"));
        Ok((false, Some("child:op:7".into())))
    });
    let inspect = |state: &State| {
        writer_barrier(
            &state.agent_writes,
            Some(&observed),
            &edit,
            false,
            &Cancel::default(),
        )
    };
    let live: InspectWriter = Arc::new(|_, _, _| Ok((true, None)));
    let gate = |i: &Invocation| {
        writer_barrier(
            &parent.agent_writes,
            Some(&live),
            i,
            false,
            &Cancel::default(),
        )
    };
    assert_eq!(gate(&launch).unwrap().effects(), Effects::KnownResult);
    let reader = Invocation {
        arguments: Json::parse(r#"{"paths":[]}"#).unwrap(),
        ..launch.clone()
    };
    assert!(gate(&reader).is_none());
    let collision = Invocation {
        name: "agent_status".into(),
        revision: "local".into(),
        ..edit.clone()
    };
    assert!(gate(&collision).is_some());
    let blocked = inspect(&parent).expect("write fenced by child archive");
    assert_eq!(blocked.effects(), Effects::Unknown);
    let result = outcome(&edit, blocked);
    let detail = Json::parse(result.result.output()).unwrap();
    assert_eq!(detail.text_field("unknown_operation"), Ok("child:op:7"));
    assert_eq!(
        detail.field("parent_tool_started").unwrap().boolean(),
        Ok(false)
    );

    // Cancellation can be durable before the late tool result. Reopen solely from the journal.
    let mut reopened = initial;
    for e in events.into_iter().chain([
        event("cancel"),
        event("outcome")
            .with("result", result.save().unwrap())
            .unwrap(),
    ]) {
        reopened.apply(&e).unwrap();
    }
    assert!(inspect(&reopened).is_some());
    let resume = event("resume")
        .with("command", Json::string("consent").unwrap())
        .unwrap()
        .with("unknown_operation", Json::string(&edit.operation).unwrap())
        .unwrap();
    assert!(
        reopened
            .apply(
                &resume
                    .clone()
                    .with("automatic", Json::parse("true").unwrap())
                    .unwrap()
            )
            .is_err()
    );
    assert!(inspect(&reopened).is_some());
    reopened.apply(&resume).unwrap();
    assert!(inspect(&reopened).is_none());
    let live_unknown: InspectWriter = Arc::new(|_, _, _| Ok((true, Some("child:op:7".into()))));
    let blocked = writer_barrier(
        &reopened.agent_writes,
        Some(&live_unknown),
        &edit,
        false,
        &Cancel::default(),
    )
    .expect("acknowledged effect cannot release a live writer");
    assert_eq!(blocked.effects(), Effects::KnownResult);
    assert!(
        std::str::from_utf8(blocked.output())
            .unwrap()
            .contains("agent_still_writing")
    );
    assert!(
        !reopened
            .turn
            .as_ref()
            .unwrap()
            .repeats_unknown_call(&edit.name, &edit.arguments)
    );
    let another: InspectWriter = Arc::new(|_, _, _| Ok((false, Some("child:op:8".into()))));
    assert!(
        writer_barrier(
            &reopened.agent_writes,
            Some(&another),
            &edit,
            false,
            &Cancel::default()
        )
        .is_some()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn early_parent_final_waits_for_late_unknown_child_write_and_manual_resume() {
    finish_with_unavailable_helper_report(true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn unavailable_read_only_helper_report_does_not_pause_the_lead() {
    finish_with_unavailable_helper_report(false).await;
}

async fn finish_with_unavailable_helper_report(writable: bool) {
    use crate::tools::registry::Registry;
    use std::sync::atomic::{AtomicBool, Ordering};
    let directory = std::env::temp_dir().join(format!(
        "ansa-late-child-{}",
        crate::auth::pkce::random_token(16).unwrap()
    ));
    ansa_linux::fs::create_private_leaf(&directory).unwrap();
    let fixture = crate::frontend::app::pure_tools().unwrap();
    let mut registry = Registry::new();
    for name in ["list_directory", "read_file", "search_files", "edit_file"] {
        let mut d = fixture.definition("get_test_value").unwrap().clone();
        d.descriptor.name = name.into();
        registry.register(d).unwrap();
    }
    let tools = registry.snapshot();
    let request = Request::new(
        crate::frontend::app::binding(),
        Epoch {
            id: "epoch".into(),
            instructions: "Fixture".into(),
            exact_state: Json::parse("{}").unwrap(),
        },
        tools.advertisement().clone(),
        vec![],
    )
    .unwrap();
    let generate: Generate = Arc::new(move |req, _, _| {
        let recovered = req.input.iter().any(|x| {
            x.text_field("content")
                .is_ok_and(|s| s.contains("child:op:7"))
        });
        let report_unavailable = req.input.iter().any(|x| {
            x.text_field("content").is_ok_and(|s| {
                s.contains(r#""agent_id":"child""#)
                    && s.contains(r#""state":"unavailable""#)
                    && s.contains(r#""diagnostic":"journal_directory_open""#)
            })
        });
        let launched = req
            .input
            .iter()
            .any(|x| x.text_field("type") == Ok("function_call_output"));
        let item = if launched {
            let text = if report_unavailable && (!writable || recovered) {
                "Inspected unavailable helper report"
            } else {
                "Premature success"
            };
            serde_json::json!({"type":"message","id":"m","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]})
        } else {
            let paths = if writable { vec!["file"] } else { vec![] };
            let arguments =
                serde_json::json!({"task":"Inspect the workspace", "paths":paths, "read_paths":[]});
            serde_json::json!({"type":"function_call","id":"launch","call_id":"launch","namespace":"omh","name":"start_agent",
                "arguments":arguments.to_string(),"status":"completed"})
        };
        native::load(&Json::object(vec![
            ("request", req.save()?),
            ("id", Json::string("r")?),
            ("model", Json::string(&req.binding.returned_model)?),
            (
                "items",
                Json::parse(&serde_json::json!([item]).to_string())?,
            ),
        ])?)
    });
    let (live, active) = watch::channel(0);
    let opened = live.clone();
    let settled = Arc::new(AtomicBool::new(false));
    let finished = settled.clone();
    let options = Options {
        directory: Some(directory.clone()),
        delegate: Some(Arc::new(move |_, _, call, _| {
            assert_eq!(call.name, START);
            opened.send_replace(1);
            let live = opened.clone();
            let finished = finished.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                finished.store(true, Ordering::Release);
                live.send_replace(0);
            });
            Outcome::succeeded(r#"{"status":"started","agent_id":"child"}"#.into())
        })),
        delegate_scope: Some(DelegateScope {
            active,
            cancel: Arc::new(|| panic!("the lead's final answer cancelled its helper")),
            report: Arc::new(|_, _| Err("journal_directory_open")),
            inspect_writer: Arc::new(move |id, _, _| {
                assert!(writable);
                assert_eq!(id, "child");
                assert!(settled.load(Ordering::Acquire));
                Ok((false, Some("child:op:7".into())))
            }),
        }),
        ..Options::default()
    };
    let mut runtime = Runtime::new(
        "parent".into(),
        request,
        tools,
        generate,
        Limits::default(),
        options,
    )
    .unwrap();
    runtime.ready().await.unwrap();
    let handle = runtime.handle();
    let command = |id: &str, payload| RuntimeCommand {
        schema_version: 1,
        session: handle.session().clone(),
        incarnation: handle.incarnation().clone(),
        turn: "turn".into(),
        command: id.into(),
        payload,
    };
    assert_eq!(
        handle
            .post(command(
                "start",
                CommandPayload::Submit(Submit {
                    text: "Check".into(),
                    mode: AgentMode::Lead
                })
            ))
            .await
            .unwrap(),
        PostStatus::Accepted
    );
    if writable {
        let (request, operation) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match handle.next_event().await.unwrap().payload {
                    EventPayload::Done => panic!("parent published an unchecked success"),
                    EventPayload::FrontendSnapshot(view)
                        if view.diagnostic == "delegate_effect_unknown" =>
                    {
                        break (view.request.unwrap(), view.recovery_operation.unwrap());
                    }
                    EventPayload::RuntimeError { diagnostic, .. } => {
                        assert_eq!(diagnostic, "delegate_effect_unknown")
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            handle
                .post(command(
                    "accept",
                    CommandPayload::ResumeUnknown(request, operation)
                ))
                .await
                .unwrap(),
            PostStatus::Accepted
        );
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut corrected = false;
        loop {
            match handle.next_event().await.unwrap().payload {
                EventPayload::TextDelta { text }
                    if text == "Inspected unavailable helper report" =>
                {
                    corrected = true
                }
                EventPayload::Done => {
                    assert!(corrected);
                    break;
                }
                EventPayload::RuntimeError { diagnostic, .. } => panic!("{diagnostic}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}
