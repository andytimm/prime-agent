"""Fake ACP model: open the advertised *real* stdio MCP process and call it."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

assert not any(k.startswith("PRIME_AGENT_INTERNAL_") for k in os.environ)
assert "PRIME_AGENT_ACP_COMMANDS" not in os.environ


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
for line in sys.stdin:
    request = json.loads(line)
    method, params = request["method"], request["params"]
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
    elif method in ("session/new", "session/load"):
        server, = params["mcpServers"]
        assert server["name"] == "prime_parent"
        config_env = {entry["name"]: entry["value"] for entry in server["env"]}
        assert list(config_env) == ["PRIME_AGENT_INTERNAL_ACP_PARENT_BRIDGE"]
        result = {"sessionId": "fake-parent-bridge-session"}
    elif method == "session/prompt":
        assert params["sessionId"] == "fake-parent-bridge-session"
        prompt = params["prompt"][0]["text"]
        if prompt == "explicit recovery check":
            send(method="session/update", params={"sessionId": params["sessionId"], "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "E2E_RECOVERED"}}})
            send(id=request["id"], result={"stopReason": "end_turn"})
            continue
        if prompt.startswith("[answer from parent]"):
            assert prompt == "[answer from parent]\n\nE2E_PARENT_ANSWER"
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
            send(method="session/update", params={"sessionId": params["sessionId"], "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text":
                    "E2E_CHILD_FINAL"}}})
            send(id=request["id"], result={"stopReason": "end_turn"})
            continue
        asking = "Ask the fixture question" in prompt
        with subprocess.Popen([server["command"], *server["args"]],
                              env={**os.environ, **config_env}, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as helper:
            greeting = call(helper, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                                    "clientInfo": {"name": "fixture", "version": "0"}})
            assert greeting["protocolVersion"] == "2025-06-18"
            helper.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
            tools = {tool["name"]: tool for tool in call(helper, "tools/list")["tools"]}
            tool = tools["send_parent_message"]
            assert set(tool["inputSchema"]["properties"]) == {"message"}
            rejected = call(helper, "tools/call", {"name": tool["name"], "arguments": {
                "message": "FORGED_MCP_BODY", "recipient": "someone", "sender": "spoofed"}})
            assert rejected["isError"], rejected
            tool_name = "ask_parent" if asking else tool["name"]
            accepted = call(helper, "tools/call", {"name": tool_name, "arguments": {
                "message": "REAL_ACP_MCP_PARENT_INBOX_MARKER"}})
            assert not accepted["isError"], accepted
            receipt = json.loads(accepted["content"][0]["text"])
            assert receipt["deliveryStatus"] in ("delivered", "queued"), receipt
            if asking:
                assert len(receipt["askId"]) == 32, receipt
                duplicate = call(helper, "tools/call", {"name": tool_name, "arguments": {
                    "message": "EXTRA_QUESTION"}})
                assert duplicate["isError"], duplicate
            helper.stdin.close()
            assert helper.wait(timeout=5) == 0
        Path(__file__).with_name("reaped-helper-receipt").write_text(json.dumps(receipt))
        if asking:
            import time
            gate = Path(__file__).with_name("parent-replied")
            deadline = time.monotonic() + 25
            while not gate.exists():
                assert time.monotonic() < deadline, "parent never queued its answer"
                time.sleep(0.01)
            assert not Path(__file__).with_name("resume-log").exists()
            send(method="session/update", params={"sessionId": params["sessionId"], "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "I asked the parent; waiting for a reply."}}})
        else:
            send(method="session/update", params={"sessionId": params["sessionId"], "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text":
                    "REAPED_MCP_HELPER_RECEIPT " + receipt["id"]}}})
        result = {"stopReason": "end_turn"}
    else:
        raise AssertionError(method)
    send(id=request["id"], result=result)
