//! Real child process speaking deterministic ACP. No provider credentials.
#![cfg(unix)]

use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn tagged_reply_requires_current_yield_and_parent_and_is_consumed_at_most_once() {
    let engine = AcpEngine::with_command(
        "fixture/default".into(),
        Err(anyhow::anyhow!("must not connect")),
    );
    let mut state = engine.ask.lock().unwrap();
    state.pending = Some(ParentAsk {
        id: "ask-id".into(),
        parent: "actual-parent".into(),
        sent: true,
        yielded: false,
    });
    let reply = "[prime-parent-reply ask-id]\nconfirmed answer";
    assert!(state.take_reply("actual-parent", reply).is_none());
    state.pending.as_mut().unwrap().yielded = true;
    assert!(state.take_reply("sibling", reply).is_none());
    assert!(state
        .take_reply("actual-parent", "[prime-parent-reply other-id]\nwrong ask")
        .is_none());
    drop(state);
    assert!(engine.waiting_for_parent());
    engine.abort_in_flight_turn();
    assert!(!engine.waiting_for_parent());
    assert!(engine
        .ask
        .lock()
        .unwrap()
        .take_reply("actual-parent", reply)
        .is_none());
    let mut restarted = AskState::default();
    assert!(restarted.take_reply("actual-parent", reply).is_none());
    restarted.pending = Some(ParentAsk {
        id: "ask-id".into(),
        parent: "actual-parent".into(),
        sent: true,
        yielded: true,
    });
    assert_eq!(
        restarted.take_reply("actual-parent", reply).as_deref(),
        Some("confirmed answer")
    );
    assert!(restarted.take_reply("actual-parent", reply).is_none());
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
def notify(session, kind, **kwargs):
    send(method="session/update", params={"sessionId":session,"update":{"sessionUpdate":kind,**kwargs}})
for line in sys.stdin:
    f = json.loads(line)
    m = f["method"]; p = f["params"]
    if m == "initialize":
        assert p["protocolVersion"] == 1 and p["clientCapabilities"] == {}
        output = {"protocolVersion":1,"agentCapabilities":{"loadSession":True}}
        if identity in ("agy", "name-only"):
            output["agentInfo"] = {"name":"Antigravity ACP Server","version":"1.5.25"}
        if identity in ("agy", "capability-only"):
            output["agentCapabilities"]["_meta"] = {"antigravity":{"autoReview":True}}
    elif m == "session/new":
        server = next((s["name"] for s in p["mcpServers"]), "prime_parent")
        output = {"sessionId":"acp-a"}
    elif m == "session/load":
        assert p["sessionId"] == "acp-a"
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
            mode = prompt.split()[1]
            name = f"mcp_{server}_send_parent_message"
            tool = {"name":name,"toolCallId":"t1","rawInput":{"message":"hello"}}
            options = [{"kind":"allow_always","optionId":"always","name":"Always"},
                       {"kind":"reject_once","optionId":"reject","name":"Reject"},
                       {"kind":"allow_once","optionId":"native-once","name":"Once"}]
            sid = session
            if mode == "ask":
                tool.update(name=f"mcp_{server}_ask_parent", rawInput={"message":"question?","toolSummary":"Ask parent"})
            if mode == "session": sid = "wrong session"
            if mode == "name": tool["name"] = "mcp_prime_parent_send_parent_message"
            if mode == "tool": tool["name"] = f"mcp_{server}_send_parent_message_extra"
            if mode == "title": tool["title"] = tool.pop("name")
            if mode == "args": tool["rawInput"]["recipient"] = "sibling"
            if mode == "empty": tool["rawInput"]["message"] = "  "
            if mode == "raw": tool.pop("rawInput")
            if mode == "summary": tool["rawInput"]["toolSummary"] = {"not":"text"}
            if mode == "call": tool["toolCallId"] = "wrong-tool-call"
            if mode == "once": options.pop()
            if mode == "alias": options[0]["optionId"] = "native-once"
            notify(session,"tool_call",toolCallId="t1",title="Untrusted display label",status="in_progress")
            notify(session,"tool_call_update",toolCallId="t1",status="pending")
            if mode == "completed": notify(session,"tool_call_update",toolCallId="t1",status="completed")
            send(id="permission",method="session/request_permission",params={
                "sessionId":sid,"toolCall":tool,"options":options})
            expected = {"outcome":"selected","optionId":"native-once"} if mode in ("send", "ask") else {"outcome":"cancelled"}
            got = read()
            assert got == {"jsonrpc":"2.0","id":"permission","result":{"outcome":expected}}, (mode, got)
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
    let mut connection = Connection::start(&argv, temp.path()).unwrap();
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
async fn parent_permission_follows_the_negotiated_adapter_not_the_route() {
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("adapter");
    std::fs::write(&bin, ACP_FIXTURE).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    for (route, identity, allowed) in [
        ("arbitrary/alias", "agy", true),
        ("agy/default", "other", false),
        ("agy/default", "name-only", false),
        ("agy/default", "capability-only", false),
    ] {
        let engine = AcpEngine::with_command(
            route.into(),
            Ok(vec![
                bin.to_str().unwrap().into(),
                "arg with spaces".into(),
                "$(literal)".into(),
                identity.into(),
            ]),
        )
        .with_parent_sender(
            std::sync::Arc::new(crate::supervisor_link::SupervisorLink::new(
                temp.path().join("unused.sock"),
            )),
            "fixture-child".into(),
            "unused-token".into(),
        );
        engine.set_session_file(temp.path().join(format!("{identity}.jsonl")));
        let token = CancellationToken::new();
        let mut live = engine.connect(&token).await.unwrap();
        let mut declined = 0;
        live.connection.call("session/prompt", json!({
            "sessionId":live.session,
            "prompt":[{"type":"text","text":if allowed {"permission send"} else {"permission off"}}]
        }), &token, |event| {
            declined += usize::from(matches!(event, PromptEvent::PermissionDeclined(_)));
            true
        }).await.unwrap_or_else(|error| panic!("{identity}: {error}"));
        assert_eq!(declined, usize::from(!allowed), "{identity}");
    }
}

#[tokio::test]
async fn agy_parent_permission_is_session_local_and_allow_once_only() {
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("fake-acp");
    std::fs::write(&bin, ACP_FIXTURE).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let argv = vec![
        bin.to_str().unwrap().into(),
        "arg with spaces".into(),
        "$(literal)".into(),
        "agy".into(),
    ];
    let mut connection = Connection::start(&argv, temp.path()).unwrap();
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
    let bridge = parent_bridge::ParentBridge::bind(&hello).unwrap();
    let opened = connection
        .call(
            "session/new",
            json!({"cwd":temp.path(),"mcpServers":[bridge.server_config().unwrap()]}),
            &token,
            |_| true,
        )
        .await
        .unwrap();
    for mode in [
        "off",
        "session",
        "name",
        "tool",
        "title",
        "args",
        "empty",
        "raw",
        "summary",
        "call",
        "completed",
        "once",
        "alias",
        "send",
        "ask",
    ] {
        if mode == "session" {
            connection.parent_permission = bridge.permission(opened["sessionId"].as_str().unwrap());
        }
        let mut declined = 0;
        connection.call("session/prompt", json!({"sessionId":opened["sessionId"], "prompt":[{"type":"text","text":format!("permission {mode}")}]}), &token, |event| {
            declined += usize::from(matches!(event, PromptEvent::PermissionDeclined(_)));
            true
        }).await.unwrap_or_else(|error| panic!("{mode}: {error}"));
        assert_eq!(
            declined,
            usize::from(!matches!(mode, "session" | "send" | "ask")),
            "{mode}"
        );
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
    let mut connection = Connection::start(&argv, temp.path()).unwrap();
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
        result = {"protocolVersion":1,"agentCapabilities":{"loadSession":True},"authMethods":[]}
    elif method == "session/new":
        result = {"sessionId":"fixture-session-id"}
    elif method == "session/load":
        assert params["sessionId"] == "fixture-session-id"
        result = {}
    elif method == "session/prompt":
        assert params["sessionId"] == "fixture-session-id"
        text = params["prompt"][0]["text"]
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
                images: vec![],
                source: "test".into(),
                agent_message_id: None,
                custom_message: None,
                batch: vec![],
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
        let engine = AcpEngine::with_command(
            "fixture/default".into(),
            Ok(vec![
                adapter.to_str().unwrap().to_string(),
                receipts.to_str().unwrap().to_string(),
            ]),
        );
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
        engine.run_prompt(
            1,
            PromptRequest {
                message: prompt.into(),
                images: vec![],
                source: "test".into(),
                agent_message_id: None,
                custom_message: None,
                batch: vec![],
            },
            &|| false,
            &mut |event| {
                events.push(event);
                true
            },
        );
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
        r#"[]"#,
        r#"{"agy/default":[]}"#,
        r#"{"agy/default":["agy"]}"#,
        r#"{"agy//default":["/absolute/agy"]}"#,
        r#"{"agy/default":["/absolute/agy","\u0000"]}"#,
    ] {
        assert!(parse_commands(invalid).is_err(), "{invalid}");
    }
}
