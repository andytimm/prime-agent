"""Fake ACP model: open the advertised *real* stdio MCP process and call it."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

assert not any(k.startswith("PRIME_AGENT_INTERNAL_") for k in os.environ)
assert "PRIME_AGENT_ACP_COMMANDS" not in os.environ
assert "PRIME_AGENT_ACP_PERMISSION_MODE" not in os.environ


def send(**body):
    print(json.dumps({"jsonrpc": "2.0", **body}), flush=True)


def call(helper, method, params=None):
    request_id = call.next_id
    call.next_id += 1
    helper.stdin.write(json.dumps({"jsonrpc": "2.0", "id": request_id,
                                   "method": method, "params": params or {}}) + "\n")
    helper.stdin.flush()
    reply = json.loads(helper.stdout.readline())
    assert reply["id"] == request_id, reply
    return reply["result"]


call.next_id = 1


def family_message(message):
    with subprocess.Popen([server["command"], *server["args"]],
                          env={**os.environ, **config_env}, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as helper:
        call(helper, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                    "clientInfo": {"name": "fixture", "version": "0"}})
        helper.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        names = {tool["name"] for tool in call(helper, "tools/list")["tools"]}
        assert names == {"list_agents", "recent_messages", "progress_note", "send_agent_message"}, names

        def invoke(name, **args):
            result = call(helper, "tools/call", {"name": name, "arguments": args})
            assert not result["isError"], result
            return json.loads(result["content"][0]["text"])

        parent, = invoke("list_agents")["agents"]
        assert (parent["relationship"], parent["name"]) == ("parent", "mcp-bridge-parent"), parent
        note = invoke("progress_note", message="Sending fixture update")
        assert note == {"ok": True, "message": "Sending fixture update"}, note
        rejected = call(helper, "tools/call", {"name": "send_agent_message", "arguments": {
            "message": "FORGED_MCP_BODY", "sender": "spoofed"}})
        assert rejected["isError"], rejected
        receipt = invoke("send_agent_message", message=message, receiver_role="parent")
        assert receipt["deliveryStatus"] in ("delivered", "queued"), receipt
        helper.stdin.close()
        assert helper.wait(timeout=5) == 0
        return receipt


for line in sys.stdin:
    request = json.loads(line)
    method, params = request["method"], request["params"]
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
    elif method in ("session/new", "session/load"):
        server, = params["mcpServers"]
        assert server["name"] == "prime_family"
        config_env = {entry["name"]: entry["value"] for entry in server["env"]}
        assert list(config_env) == ["PRIME_AGENT_INTERNAL_ACP_FAMILY_BRIDGE"]
        result = {"sessionId": "fake-family-bridge-session"}
    elif method == "session/prompt":
        assert params["sessionId"] == "fake-family-bridge-session"
        prompt = params["prompt"][0]["text"]
        if prompt == "explicit recovery check":
            answer = "E2E_RECOVERED"
        elif "E2E_PARENT_FOLLOWUP" in prompt:
            assert "Prime Agent subagent context" not in prompt, prompt
            log = Path(__file__).with_name("resume-log")
            with log.open("a") as out:
                out.write("prompt\n")
            if Path(__file__).with_name("crash-at-reply").exists():
                os.kill(os.getppid(), signal.SIGKILL)
                sys.exit(0)
            if Path(__file__).with_name("stop-at-reply").exists():
                cancel = json.loads(sys.stdin.readline())
                assert cancel == {"jsonrpc": "2.0", "method": "session/cancel",
                                  "params": {"sessionId": params["sessionId"]}}, cancel
                Path(__file__).with_name("cancel-observed").touch()
                # Deliberately race a "successful" finish against the cancellation.
            if Path(__file__).with_name("interim-message").exists():
                family_message("E2E_INTERIM_MESSAGE")
            answer = "E2E_CHILD_FINAL"
        else:
            assert "prime_family" in prompt and "Send the fixture message" in prompt, prompt
            receipt = family_message("REAL_ACP_MCP_PARENT_INBOX_MARKER")
            Path(__file__).with_name("reaped-helper-receipt").write_text(json.dumps(receipt))
            answer = "E2E_INITIAL_FINAL"
        send(method="session/update", params={"sessionId": params["sessionId"], "update": {
            "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": answer}}})
        result = {"stopReason": "end_turn"}
    else:
        raise AssertionError(method)
    send(id=request["id"], result=result)
