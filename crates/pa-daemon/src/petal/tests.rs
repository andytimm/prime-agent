//! Real child process speaking deterministic ACP. No provider credentials.
#![cfg(unix)]

use super::*;
use std::os::unix::fs::PermissionsExt;

const ACP_FIXTURE: &str = r#"#!/usr/bin/env python3
import json, os, sys
assert not any(k.startswith("PRIME_AGENT_INTERNAL_") for k in os.environ)
assert sys.argv[1:] == ["acp", "fixture/default"]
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
    elif m == "session/new":
        output = {"sessionId":"petal-a"}
    elif m == "session/load":
        assert p["sessionId"] == "petal-a"
        notify("petal-a", "agent_message_chunk", content={"type":"text","text":"old transcript"})
        output = {}
    elif m == "session/prompt":
        session = p["sessionId"]
        prompt = p["prompt"][0]["text"]
        if prompt == "cancel":
            notify(session,"agent_message_chunk",content={"type":"text","text":"waiting"})
            assert read() == {"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}
            output = {"stopReason":"cancelled"}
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
    let bin = temp.path().join("fake-petal");
    std::fs::write(&bin, ACP_FIXTURE).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut connection = Connection::start(&bin, "fixture/default", temp.path(), None).unwrap();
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
    let engine = PetalEngine::new("fixture/default".into());
    let mut events = Vec::new();
    let mut output = TurnOutput::default();
    let result = connection
        .call(
            "session/prompt",
            json!({"sessionId":opened["sessionId"],"prompt":[{"type":"text","text":"one"}]}),
            &token,
            |update| {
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
    ] if tool_name == "petal"));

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
async fn persisted_binding_reopens_without_delivering_history_to_the_turn() {
    let temp = tempfile::tempdir().unwrap();
    let prime = temp.path().join("prime.jsonl");
    assert!(read_binding(&prime).unwrap().is_none());
    save_binding(
        &prime,
        &Binding {
            route: "fixture/default".into(),
            session: "petal-a".into(),
        },
    )
    .unwrap();
    let binding = read_binding(&prime).unwrap().unwrap();
    assert_eq!(
        (binding.route.as_str(), binding.session.as_str()),
        ("fixture/default", "petal-a")
    );
    let bin = temp.path().join("fake-petal");
    std::fs::write(&bin, ACP_FIXTURE).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut connection = Connection::start(&bin, &binding.route, temp.path(), None).unwrap();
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
            |update| {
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
#[ignore = "requires a separately built Petal executable in PA_TEST_PETAL_BIN"]
fn real_petal_preserves_the_native_binding_and_does_not_replay_prompts() {
    let bin = std::env::var("PA_TEST_PETAL_BIN").expect("absolute Petal binary path");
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
    let config_dir = temp.path().join("config/petal");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), format!(
        "delegation = false\n[[accounts]]\nname = \"fixture\"\n[[accounts.models]]\nid = \"fixture/default\"\ncommand = {command}\n",
        command = json!([adapter, receipts]),
    )).unwrap();
    let launch = temp.path().join("launch-petal");
    // All arguments here are shell-positional, not part of a generated prompt.
    let quote = |str: &str| format!("'{}'", str.replace('\'', "'\\''"));
    std::fs::write(
        &launch,
        format!(
        "#!/bin/sh\nexport XDG_CONFIG_HOME={} XDG_STATE_HOME={} XDG_DATA_HOME={}\nexec {} \"$@\"\n",
        quote(config_dir.parent().unwrap().to_str().unwrap()),
        quote(temp.path().join("state").to_str().unwrap()),
        quote(temp.path().join("data").to_str().unwrap()),
        quote(&bin),
    ),
    )
    .unwrap();
    std::fs::set_permissions(&launch, std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = temp.path().join("prime.jsonl");
    let run = |engine: &PetalEngine, prompt: &str, reply: &str| {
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
        let mut engine = PetalEngine::new("fixture/default".into());
        engine.executable = Some(launch.clone());
        engine.set_session_file(file.clone());
        engine
    };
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
