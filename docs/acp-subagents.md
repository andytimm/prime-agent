# Native ACP subagents

Use a signed-in native agent as a named Prime child. Prime owns the child and its inbox; the ACP adapter owns the conversation, native tools, and provider account. Prime does not meter that account’s usage.

## Pick an adapter

Install and sign in to [Claude ACP](https://github.com/agentclientprotocol/claude-agent-acp) or the [Antigravity CLI](https://antigravity.google/docs/cli/acp/). Prime looks for `claude-agent-acp` and `agy` on the daemon’s `PATH`, then checks `~/.local/bin/claude-agent-acp` and `/opt/homebrew/bin/agy` respectively. No Petal installation is required.

Use `acp/claude` or `acp/agy` for the adapter’s default model. Add a model suffix such as `acp/claude/opus` or `acp/agy/gemini-4-neon` to request a specific model. `rlm.find_models("acp")` lists selectors; availability depends on the adapter and account. If Prime has an `allowedModels` list, include the full selector there.

To override discovery or define a custom route, set `PRIME_AGENT_ACP_COMMANDS` **before starting the daemon**. Each value is an argument vector starting with an absolute executable path, not a shell command:

```sh
export PRIME_AGENT_ACP_COMMANDS='{"claude":["/custom/bin/claude-agent-acp"]}'
```

## Review and follow up

```python
child = await rlm.spawn(
    "Review this diff for correctness risks. Do not edit files.",
    name="reviewer", model="acp/claude/opus", thinking="high",
)
print(await rlm.collect(child, timeout_ms=30_000))
await agent_message.send(
    "Please implement the first fix you recommended.",
    receiver_role="child", receiver_name=child.name,
)
```

`thinking=` requests a reasoning level through the adapter. Read the initial result with `rlm.collect`. An ordinary message from the parent continues the same native conversation. Prime delivers the child’s follow-up answer to the parent inbox unless the child already messaged the parent explicitly during that turn. You can also open the child in **Agents**. After a worker restart, Prime asks the adapter to reopen the saved conversation; it does not replay a prompt whose delivery is uncertain.

On Unix the session-local `prime_family` MCP server gives the native agent four tools:

- `list_agents` lists its parent and siblings.
- `send_agent_message` sends a message or question to its parent, or to a named sibling.
- `recent_messages` reads a bounded transcript preview from the parent or a sibling.
- `progress_note` reports brief in-flight status without sending an inbox message.

A native tool filter can hide these tools even if the adapter lists the server as connected. Prime does not lend the child its terminal or filesystem tools. The native agent still runs its own tools with the operator’s privileges.

## Permissions

By default ACP children mirror Prime’s unattended tool use: `bypass` allows adapter permission requests, not just family messages. To change this, set `PRIME_AGENT_ACP_PERMISSION_MODE` to `auto`, `default`, or `accept-edits` before starting the daemon. Outside `bypass`, Prime does not approve separate ACP permission requests on the operator’s behalf. This is not a sandbox: use trusted adapters and share only content the native provider may receive.

ACP selectors are for ordinary daemon-backed `rlm.spawn` children, not top-level Prime models or Decision children.
