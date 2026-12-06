# Native ACP subagents

Prime owns the named child, its messages, and the Agents view. The configured ACP command runs the native agent and owns sign-in, model selection, tools, and the native conversation. No Petal installation is needed.

## Configure the daemon

Install the [Claude ACP adapter](https://github.com/agentclientprotocol/claude-agent-acp) or the [Antigravity CLI](https://antigravity.google/docs/cli/acp/) and sign in through the native runtime. Before starting the Prime daemon, set the routes you want to expose. Use absolute executable paths; the arrays are argument vectors, not shell commands.

```sh
export PRIME_AGENT_ACP_COMMANDS='{
  "claude/default": ["/absolute/path/to/claude-agent-acp"],
  "agy/default": ["/opt/homebrew/bin/agy", "acp"]
}'
```

An already-running daemon keeps its launch environment. If Prime has an `allowedModels` list, add the full selectors (for example `acp/agy/default`). A route is a local name; its command and native settings determine which model actually runs.

## Work with a child

```python
print(await rlm.find_models("acp"))
child = await rlm.spawn(
    "Review this diff for correctness risks. Do not edit files.",
    name="neon-review",
    model="acp/agy/default",
)
print(await rlm.collect(child, timeout_ms=30_000))
```

Open the named child in **Agents** and continue the conversation, or use `agent_message.send(..., receiver_role="child", receiver_name="neon-review")` from its parent. After a worker stops, Prime asks the adapter to reopen the saved session. If that fails, Prime reports the failure rather than starting a new conversation or replaying an old task.

On Unix, the session-local `prime_parent` MCP server lets the child send one-way updates (`send_parent_message`) or ask one question at a time (`ask_parent`, with `{"message":"…"}`). After asking, the child should end its current ACP turn without doing more work. The ask is cooperative: Prime only shows the child as waiting once the ACP turn ends. A short acknowledgment from the child is not the task result. The parent can answer before or after the child yields:

```python
# Copy ask_id from [Prime question: …] in the child’s message.
await agent_message.send(
    f"[prime-parent-reply {ask_id}]\n{answer}",
    receiver_role="child",
    receiver_name=child.name,
)
```

Prime resumes the same native conversation after the child yields. Stop disarms the wait. A worker restart does not replay an answer that might have reached the adapter. Prime reports uncertain delivery; check the native conversation before sending a fresh instruction. If the child was waiting when its worker stopped, the old question no longer authorizes an automatic resume.

The adapter must expose the bridge tools to its model. A native tool filter can hide them even if the adapter lists the MCP server as connected. For example, Claude Code’s Replfold single-tool profile hides the bridge tools. On Unix, when the adapter identifies itself as Antigravity and advertises its supported permission capability, Prime automatically allows one invocation at a time of its own two parent-message tools. Prime does not approve other ACP permission requests, override native tool filters, or lend its terminal, filesystem, other MCP servers, or agent tools. Native tools still run under the adapter's own policy. This is not a sandbox: use trusted executables, and only delegate content you can share with the native provider. If a check needs the operator's environment, run it there and hand the observed result back to the same child.

This mode is for ordinary daemon-backed `rlm.spawn` children, not top-level Prime models or Decision children. Prime does not meter the external account's usage.
