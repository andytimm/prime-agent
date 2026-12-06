//! Real child process speaking deterministic ACP. No provider credentials.
#![cfg(unix)]

use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn parent_follow_up_relays_the_final_answer_or_error() {
    let reply = |target, error| follow_up_relay(target, StopReason::Stop, "the answer", error);
    assert!(reply(None, None).is_none());
    let parent = Some("actual-parent");
    let answer = reply(parent, None).unwrap();
    assert_eq!(answer.target, "actual-parent");
    assert_eq!(answer.message, "the answer");
    assert_eq!(reply(parent, Some("failed")).unwrap().message, "failed");
}

const ACP_FIXTURE: &str = r#"#!/usr/bin/env python3
import json, os, sys
assert not any(k.startswith("PRIME_AGENT_INTERNAL_") for k in os.environ)
assert "PRIME_AGENT_ACP_COMMANDS" not in os.environ
assert sys.argv[1:3] == ["arg with spaces", "$(literal)"]
identity = sys.argv[3] if len(sys.argv) > 3 else "other"
def send(**message):
    print(json.dumps({"jsonrpc":"2.0", **message}), flush=True)
def read():
    return json.loads(sys.stdin.readline())
def notify(session, update_type, **kwargs):
    send(method="session/update", params={"sessionId":session,"update":{"sessionUpdate":update_type,**kwargs}})
for line in sys.stdin:
    f = json.loads(line)
    m = f["method"]; p = f["params"]
    if m == "initialize":
        assert p["protocolVersion"] == 1 and p["clientCapabilities"] == {}
        output = {"protocolVersion":1,"agentCapabilities":{"loadSession":True}}
        if identity in ("agy", "name-only"):
            output["agentInfo"] = {"name":"Antigravity ACP Server","version":"1.5.25"}
        elif identity == "claude":
            output["agentInfo"] = {"name":"@agentclientprotocol/claude-agent-acp","version":"0.115.0"}
        if identity in ("agy", "capability-only"):
            output["agentCapabilities"]["_meta"] = {"antigravity":{"autoReview":True}}
    elif m == "session/new":
        if identity == "claude":
            assert p.get("_meta") == {"claudeCode":{"options":{"settingSources":["project","local"]}}}, p
        else:
            assert "_meta" not in p, p
        output = {"sessionId":"acp-a"}
    elif m == "session/load":
        assert p["sessionId"] == "acp-a"
        if identity == "claude":
            assert p.get("_meta") == {"claudeCode":{"options":{"settingSources":["project","local"]}}}, p
        else:
            assert "_meta" not in p, p
        notify("acp-a", "agent_message_chunk", content={"type":"text","text":"old transcript"})
        output = {}
    elif m == "session/prompt":
        session = p["sessionId"]
        prompt = p["prompt"][0]["text"]
        if prompt == "cancel":
            notify(session,"agent_message_chunk",content={"type":"text","text":"waiting"})
            assert read() == {"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}
            output = {"stopReason":"cancelled"}
        elif prompt.startswith("permission "):
            _, case, expected_id = prompt.split()
            options = [{"kind":"reject_once","optionId":"no","name":"Reject"},
                       {"kind":"allow_always","optionId":"always","name":"Always"},
                       {"kind":"allow_once","optionId":"once","name":"Once"}]
            if case == "persistent": options.pop()
            if case == "reject": options = options[:1]
            if case == "ambiguous": options[0]["optionId"] = "once"
            send(id="permission", method="session/request_permission", params={
                "sessionId":"other" if case == "foreign" else session,
                "toolCall":{"toolCallId":"x","title":"Run command"},"options":options})
            expected = {"outcome":"cancelled"} if expected_id == "none" else {"outcome":"selected","optionId":expected_id}
            assert read() == {"jsonrpc":"2.0","id":"permission","result":{"outcome":expected}}
            output = {"stopReason":"end_turn"}
        elif prompt == "blocked with answer":
            for title in ("First tool", "Second tool"):
                send(id=title,method="session/request_permission",params={
                    "sessionId":session,"toolCall":{"toolCallId":title,"title":title},"options":[]})
                read()
            notify(session,"tool_call",toolCallId="t1",kind="execute")
            notify(session,"tool_call_update",toolCallId="t1",status="completed",
                   content=[{"type":"content","content":{"type":"text","text":"completed fixture"}}])
            notify(session,"agent_message_chunk",content={"type":"text","text":"partial answer"})
            output = {"stopReason":"end_turn"}
        elif prompt in ("declined", "empty", "whitespace", "pending", "no tools"):
            notify(session,"agent_thought_chunk",content={"type":"text","text":"not an answer"})
            if prompt == "declined":
                send(id="permission",method="session/request_permission",params={
                    "sessionId":session,"toolCall":{"toolCallId":"t1","title":"Write fixture"}})
                assert read() == {"jsonrpc":"2.0","id":"permission","result":{"outcome":{"outcome":"cancelled"}}}
                notify(session,"tool_call",toolCallId="t2",title="Check fixture",status="completed")
            elif prompt != "no tools":
                notify(session,"tool_call",toolCallId="t1",title="Check fixture")
                if prompt != "pending":
                    status = "failed" if prompt == "whitespace" else "completed"
                    notify(session,"tool_call_update",toolCallId="t1",status=status)
            if prompt == "whitespace":
                notify(session,"agent_message_chunk",content={"type":"text","text":" \t\n"})
            output = {"stopReason":"end_turn"}
        else:
            notify("some-other-session", "agent_message_chunk", content={"type":"text","text":"wrong"})
            notify(session,"tool_call",toolCallId="t1",title="Check fixture")
            send(id="permission",method="session/request_permission",params={"sessionId":session})
            assert read() == {"jsonrpc":"2.0","id":"permission","result":{"outcome":{"outcome":"cancelled"}}}
            notify(session,"tool_call_update",toolCallId="t1",status="completed")
            notify(session,"agent_message_chunk",content={"type":"text","text":"answer: "})
            notify(session,"agent_message_chunk",content={"type":"text","text":prompt})
            output = {"stopReason":"end_turn"}
    else:
        raise AssertionError(m)
    send(id=f["id"],result=output)
"#;

#[tokio::test]
async fn acp_turn_filters_events_declines_permission_and_cancels_on_the_same_connection() {
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("fake-acp");
    std::fs::write(&bin, ACP_FIXTURE).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let argv = vec![
        bin.to_str().unwrap().to_string(),
        "arg with spaces".into(),
        "$(literal)".into(),
    ];
    let mut connection = Connection::start(&argv, temp.path(), "test").unwrap();
    let token = CancellationToken::new();
    let hello = connection
        .call(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
            &token,
            |_| true,
        )
        .await
        .unwrap();
    assert_eq!(hello["agentCapabilities"]["loadSession"], true);
    let opened = connection
        .call(
            "session/new",
            json!({"cwd":temp.path(),"mcpServers":[]}),
            &token,
            |_| true,
        )
        .await
        .unwrap();
    let engine = AcpEngine::with_command("fixture/default".into(), Ok(argv));
    let mut events = Vec::new();
    let mut output = TurnOutput::default();
    let result = connection
        .call(
            "session/prompt",
            json!({"sessionId":opened["sessionId"],"prompt":[{"type":"text","text":"one"}]}),
            &token,
            |event| {
                let PromptEvent::Update(update) = event else {
                    return true;
                };
                output.accept(&engine, update, &mut |event| {
                    events.push(event);
                    true
                })
            },
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"stopReason":"end_turn"}));
    assert_eq!(output.answer, "answer: one");
    assert!(matches!(events.as_slice(), [
        EngineEvent::ToolExecutionStart { tool_name, .. },
        EngineEvent::ToolExecutionEnd { is_error:false, .. },
        EngineEvent::AssistantUpdate { .. }, EngineEvent::AssistantUpdate { .. }, EngineEvent::AssistantUpdate { .. }
    ] if tool_name == "acp"));
    let updates: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::AssistantUpdate {
                message: AssistantSnapshot::Wire(message),
                stream_event: Some(stream),
            } => Some((
                stream.get("delta")?.as_str()?,
                message.pointer("/content/0/text")?.as_str()?,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(updates, [("answer: ", "answer: "), ("one", "answer: one")]);

    let result = connection
        .call(
            "session/prompt",
            json!({"sessionId":opened["sessionId"],"prompt":[{"type":"text","text":"cancel"}]}),
            &token,
            |_| false,
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"stopReason":"cancelled"}));
    let fresh = CancellationToken::new();
    let followup = connection
        .call(
            "session/prompt",
            json!({"sessionId":opened["sessionId"],"prompt":[{"type":"text","text":"two"}]}),
            &fresh,
            |_| true,
        )
        .await
        .unwrap();
    assert_eq!(followup, json!({"stopReason":"end_turn"}));
}

#[tokio::test]
async fn permission_callbacks_follow_connection_policy_for_active_prompt() {
    use PermissionMode::{AcceptEdits, Auto, Bypass, Default};
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("adapter");
    std::fs::write(&bin, ACP_FIXTURE).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let argv = vec![
        bin.to_str().unwrap().into(),
        "arg with spaces".into(),
        "$(literal)".into(),
    ];
    let mut connection = Connection::start(&argv, temp.path(), "test").unwrap();
    let token = CancellationToken::new();
    for (policy, case, expected) in [
        (Bypass, "both", "once"),
        (Bypass, "persistent", "always"),
        (Bypass, "foreign", "none"),
        (Bypass, "reject", "none"),
        (Bypass, "ambiguous", "none"),
        (Auto, "both", "none"),
        (Default, "both", "none"),
        (AcceptEdits, "both", "none"),
    ] {
        connection.permission_mode = policy;
        let mut declined = false;
        connection.call("session/prompt", json!({"sessionId":"s", "prompt":[{"type":"text","text":format!("permission {case} {expected}")}]}), &token, |event| {
            declined |= matches!(event, PromptEvent::PermissionDeclined(_));
            true
        }).await.unwrap();
        assert_eq!(declined, expected == "none" && case != "foreign");
    }
}

#[tokio::test]
async fn persisted_binding_reopens_without_delivering_history_to_the_turn() {
    let temp = tempfile::tempdir().unwrap();
    let prime = temp.path().join("prime.jsonl");
    assert!(read_binding(&prime).unwrap().is_none());
    save_binding(
        &prime,
        &Binding {
            route: "fixture/default".into(),
            session: "acp-a".into(),
        },
    )
    .unwrap();
    let binding = read_binding(&prime).unwrap().unwrap();
    assert_eq!(
        (binding.route.as_str(), binding.session.as_str()),
        ("fixture/default", "acp-a")
    );
    let bin = temp.path().join("fake-acp");
    std::fs::write(&bin, ACP_FIXTURE).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let argv = vec![
        bin.to_str().unwrap().to_string(),
        "arg with spaces".into(),
        "$(literal)".into(),
    ];
    let mut connection = Connection::start(&argv, temp.path(), "test").unwrap();
    let token = CancellationToken::new();
    connection
        .call(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
            &token,
            |_| true,
        )
        .await
        .unwrap();
    connection
        .call(
            "session/load",
            json!({"sessionId":binding.session, "cwd":temp.path(),"mcpServers":[]}),
            &token,
            |_| panic!("history is not new output"),
        )
        .await
        .unwrap();
    let mut text = String::new();
    connection
        .call(
            "session/prompt",
            json!({"sessionId":binding.session,"prompt":[{"type":"text","text":"again"}]}),
            &token,
            |event| {
                let PromptEvent::Update(update) = event else {
                    return true;
                };
                if let Some(chunk) = update.pointer("/content/text").and_then(Value::as_str) {
                    text.push_str(chunk);
                }
                true
            },
        )
        .await
        .unwrap();
    assert_eq!(text, "answer: again");
}

#[test]
fn engine_preserves_the_native_binding_and_does_not_replay_prompts() {
    let temp = tempfile::tempdir().unwrap();
    let adapter = temp.path().join("adapter.py");
    let receipts = temp.path().join("prompts.txt");
    std::fs::write(
        &adapter,
        r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
for line in sys.stdin:
    req = json.loads(line)
    method = req["method"]
    params = req.get("params", {})
    if method == "initialize":
        result = {"protocolVersion":1,"agentCapabilities":{"loadSession":True,"promptCapabilities":{"image":True}},"authMethods":[]}
    elif method in ("session/new", "session/load"):
        if method == "session/load":
            assert params["sessionId"] == "fixture-session-id"
        settings = {}
        result = {"sessionId":"fixture-session-id", "configOptions":[{"id":"thought_level"}],
                  "modes":{"availableModes":[{"id":s} for s in ("bypassPermissions", "auto", "default", "acceptEdits")]}}
    elif method == "session/set_mode":
        assert params["sessionId"] == "fixture-session-id"
        settings["mode"] = params["modeId"]
        result = {}
    elif method == "session/set_config_option":
        assert params["sessionId"] == "fixture-session-id"
        settings[params["configId"]] = params["value"]
        result = {}
    elif method == "session/prompt":
        import os
        mode = os.environ.get("PRIME_AGENT_ACP_PERMISSION_MODE", "bypass")
        assert settings == {"mode":{"bypass":"bypassPermissions", "accept-edits":"acceptEdits"}.get(mode, mode),
                            "model":"neon", "thought_level":"xhigh"}
        assert params["sessionId"] == "fixture-session-id"
        text = params["prompt"][0]["text"]
        assert params["prompt"] == [{"type":"text","text":text}, {"type":"image","data":"AQ==","mimeType":"image/png"},
                                    {"type":"text","text":"next"}, {"type":"image","data":"Ag==","mimeType":"image/jpeg"}]
        with Path(sys.argv[1]).open("a") as stream:
            print(text, file=stream)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{
            "sessionId":params["sessionId"],"update":{"sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":"answer: "+text}}}}), flush=True)
        result = {"stopReason":"end_turn"}
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":result}), flush=True)
"#,
    )
    .unwrap();
    std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = temp.path().join("prime.jsonl");
    let run = |engine: &AcpEngine, prompt: &str, reply: &str| {
        let mut events = Vec::new();
        engine.run_prompt(
            1,
            PromptRequest {
                message: prompt.into(),
                images: vec![pa_agent::types::ImageContent {
                    data: "AQ==".into(),
                    mime_type: "image/png".into(),
                }],
                source: "test".into(),
                agent_message_id: None,
                custom_message: None,
                batch: vec![crate::engine::PromptBatchRow {
                    text: "next".into(),
                    images: vec![pa_agent::types::ImageContent {
                        data: "Ag==".into(),
                        mime_type: "image/jpeg".into(),
                    }],
                }],
            },
            &|| false,
            &mut |event| {
                events.push(event);
                true
            },
        );
        assert_eq!(
            events.last(),
            Some(&EngineEvent::Done(Ok(()))),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, EngineEvent::AssistantMessage(m)
            if m.pointer("/content/0/text").and_then(Value::as_str) == Some(reply))),
            "{events:?}"
        );
    };
    let engine = || {
        let engine = AcpEngine::with_resolution(
            "fixture/neon".into(),
            Ok((
                vec![
                    adapter.to_str().unwrap().to_string(),
                    receipts.to_str().unwrap().to_string(),
                ],
                Some("neon".into()),
            )),
        );
        engine.configure_create_model(EngineModelSelection {
            thinking: Some(ModelThinkingLevel::Max),
            ..Default::default()
        });
        engine.set_session_file(file.clone());
        engine
    };
    let before_dispatch = engine();
    let mut events = Vec::new();
    before_dispatch.run_prompt(
        0,
        PromptRequest {
            message: "must not reach the adapter".into(),
            images: vec![],
            source: "test".into(),
            agent_message_id: None,
            custom_message: None,
            batch: vec![],
        },
        // Flip the worker's abort flag during connection setup, before the
        // eager cancellation call has propagated to the engine's token.
        &|| file.with_extension("acp.json").exists(),
        &mut |event| {
            events.push(event);
            true
        },
    );
    assert_eq!(events.last(), Some(&EngineEvent::DoneAborted), "{events:?}");
    assert!(
        !receipts.exists(),
        "Stop before dispatch must send no prompt"
    );
    drop(before_dispatch);
    let first = engine();
    run(&first, "first", "answer: first");
    run(&first, "second", "answer: second");
    let session_id = read_binding(&file).unwrap().unwrap().session;
    drop(first);
    let reopened = engine();
    run(&reopened, "third", "answer: third");
    assert_eq!(read_binding(&file).unwrap().unwrap().session, session_id);
    assert_eq!(
        std::fs::read_to_string(receipts).unwrap(),
        "first\nsecond\nthird\n"
    );
}

#[test]
fn engine_reports_end_turn_without_assistant_text_as_error() {
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("fake-acp");
    std::fs::write(&bin, ACP_FIXTURE).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let engine = AcpEngine::with_command(
        "fixture/default".into(),
        Ok(vec![
            bin.to_str().unwrap().to_string(),
            "arg with spaces".into(),
            "$(literal)".into(),
        ]),
    );
    engine.set_session_file(temp.path().join("prime.jsonl"));

    let request = |text: &str| PromptRequest {
        message: text.into(),
        images: vec![],
        source: "test".into(),
        agent_message_id: None,
        custom_message: None,
        batch: vec![],
    };
    let mut events = Vec::new();
    engine.run_prompt(0, request("blocked with answer"), &|| false, &mut |event| {
        events.push(event);
        true
    });
    assert!(events.iter().any(|event| matches!(event, EngineEvent::ToolExecutionStart {args, ..} if args == &json!({"title":"execute"}))));
    assert!(events.iter().any(|event| matches!(event, EngineEvent::ToolExecutionEnd {result, ..} if result == &json!({"content":[{"type":"text","text":"completed fixture"}]}))));
    assert!(events.iter().any(|event| matches!(event, EngineEvent::AssistantMessage(message) if message.pointer("/content/0/text") == Some(&json!("partial answer\n\n[Blocked by ACP permission: \"First tool\", \"Second tool\"]")))));
    let mut with_image = request("must not dispatch");
    with_image.images.push(pa_agent::types::ImageContent {
        data: "AQ==".into(),
        mime_type: "image/png".into(),
    });
    events.clear();
    engine.run_prompt(0, with_image, &|| false, &mut |event| {
        events.push(event);
        true
    });
    assert!(
        matches!(events.last(), Some(EngineEvent::Done(Err(error))) if error.contains("does not support image prompts"))
    );

    for (prompt, detail) in [
        (
            "declined",
            "; Prime declined permission for \"Write fixture\" (ACP outcome: cancelled)",
        ),
        ("empty", "; last ACP tool: \"Check fixture\" (completed)"),
        ("whitespace", "; last ACP tool: \"Check fixture\" (failed)"),
        ("pending", "; last ACP tool: \"Check fixture\""),
        ("no tools", ""),
    ] {
        let expected = format!("ACP agent ended the turn without returning assistant text{detail}");
        let mut events = Vec::new();
        engine.run_prompt(1, request(prompt), &|| false, &mut |event| {
            events.push(event);
            true
        });
        assert!(
            matches!(
                events.as_slice(),
                [.., EngineEvent::AssistantMessage(message), EngineEvent::Done(Err(error))]
                    if message["stopReason"] == "error"
                        && message["errorMessage"].as_str() == Some(error.as_str())
                        && error == &expected
            ),
            "{prompt}: {events:?}"
        );
    }
}

#[test]
fn permission_mode_negotiates_only_advertised_ids() {
    let state = json!({"modes":{"availableModes":[{"id":"auto"},{"id":"bypassPermissions"},{"id":"acceptEdits"}]}});
    assert_eq!(
        negotiated_mode(PermissionMode::Bypass, &state).unwrap(),
        Some("bypassPermissions")
    );
    assert_eq!(
        negotiated_mode(PermissionMode::AcceptEdits, &state).unwrap(),
        Some("acceptEdits")
    );
    assert!(negotiated_mode(PermissionMode::Default, &state).is_err());
    let agy = json!({"modes":{"availableModes":[{"id":"auto"}]}});
    assert_eq!(
        negotiated_mode(PermissionMode::Bypass, &agy).unwrap(),
        Some("auto")
    );
    assert_eq!(
        negotiated_mode(PermissionMode::Auto, &Value::Null).unwrap(),
        None
    );
}

#[test]
fn commands_validate_routes_and_preserve_argv() {
    let input = r#"{"claude/default":["/absolute/claude-agent-acp"],"agy/default":["/absolute/agy","acp","spaces and $literal"]}"#;
    let commands = parse_commands(input).unwrap();
    assert_eq!(
        commands.into_iter().collect::<Vec<_>>(),
        vec![
            (
                "agy/default".into(),
                vec![
                    "/absolute/agy".into(),
                    "acp".into(),
                    "spaces and $literal".into()
                ]
            ),
            (
                "claude/default".into(),
                vec!["/absolute/claude-agent-acp".into()]
            ),
        ]
    );
    for invalid in [
        "[]",
        r#"{"agy/default":[]}"#,
        r#"{"agy/default":["agy"]}"#,
        r#"{"agy//default":["/absolute/agy"]}"#,
        r#"{"agy/default":["/absolute/agy","\u0000"]}"#,
    ] {
        assert!(parse_commands(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn claude_adapter_receives_project_local_setting_sources() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("acp-claude.py");
    std::fs::write(&script, ACP_FIXTURE).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let session_file = dir.path().join("child.jsonl");
    let make_engine = || {
        let engine = AcpEngine::with_command(
            "claude".into(),
            Ok(vec![
                script.to_string_lossy().into_owned(),
                "arg with spaces".into(),
                "$(literal)".into(),
                "claude".into(),
            ]),
        );
        engine.set_session_file(session_file.clone());
        engine
    };
    let make_req = |text: &str| PromptRequest {
        message: text.into(),
        images: vec![],
        source: "test".into(),
        agent_message_id: None,
        custom_message: None,
        batch: vec![],
    };
    let mut first = Vec::new();
    make_engine().run_prompt(1, make_req("first"), &|| false, &mut |event| {
        first.push(event);
        true
    });
    assert!(
        matches!(first.last(), Some(EngineEvent::Done(Ok(())))),
        "{first:?}"
    );
    let mut resumed = Vec::new();
    make_engine().run_prompt(2, make_req("second"), &|| false, &mut |event| {
        resumed.push(event);
        true
    });
    assert!(
        matches!(resumed.last(), Some(EngineEvent::Done(Ok(())))),
        "{resumed:?}"
    );
}
