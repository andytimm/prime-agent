# Petal-backed subagents

Use a configured [Petal](https://github.com/alyraffauf/petal) route as a named, daemon-backed Prime subagent. Prime owns spawning, the Agents view, task and result handling, and follow-up delivery. Petal owns model/account selection, the adapter, its authentication and permissions, and the external conversation. There is no provider API emulation, vendor-specific code, or special Prime completion skill in this path. The fork's existing Claude skill remains available separately.

## Enable in a new Prime session

Install and configure Petal first. Verify a route works in Petal on its own. The route IDs come from Petal, not Prime; below are examples from [Petal's configuration docs](https://github.com/alyraffauf/petal/blob/main/docs/configuration.md).
For a Prime-owned agent tree, set the top-level Petal option `delegation = false` to disable Petal’s own nested delegation and search tools. Keep a separate Petal TOML if you use those tools elsewhere; point `PRIME_AGENT_PETAL_CONFIG` at that file using an absolute path before launching Prime.

```bash
export PRIME_AGENT_PETAL_BIN="$(command -v petal)"
export PRIME_AGENT_PETAL_ROUTES='claude/default,antigravity/default'
prime-agent
```

`PRIME_AGENT_PETAL_BIN` must be an absolute executable path. The comma-separated routes are the exact, case-sensitive identifiers you opt into. Start a new Prime session from that terminal: an already-running session keeps its original launch environment. If Prime has an `allowedModels` list, add the full `petal/<route>` selector there as well.

In Prime's Python REPL:

```python
print(await rlm.find_models("petal"))
reviewer = await rlm.spawn(
    "Read the current diff and report correctness risks. Do not edit files.",
    name="petal-review",
    model="petal/claude/default",
)
results = await rlm.collect(reviewer, timeout_ms=30_000)
print(results)
```

Use another configured route and a different name to run a second reviewer side by side. `collect` returns a snapshot if its wait expires. To follow up with the same conversation, select the child in **Agents** or use the normal family message API:

```python
await agent_message.send(
    "Focus on edge cases in the input validation.",
    receiver_role="child",
    receiver_name="petal-review",
)
```

Inspect the child for the new reply, not just the collected result of its original task. A message arriving during an active external prompt is queued; this version does not promise in-turn steering. Stopping a running turn asks Petal to cancel over ACP and drops the connection if it does not settle promptly.

## What the boundary does and does not do

- Text answers stream into the normal child transcript. Live tool start/finish events appear in Prime; the complete tool trace remains in Petal. Prime does not meter the external account's usage.
- Follow-ups reuse the same Petal session. Prime keeps a local binding beside the session file and asks Petal to load or resume on reconnect if the adapter advertises support. If it cannot, Prime surfaces an error rather than silently starting a fresh chat or replaying a task. An interrupted in-flight task is not promised to finish.
- This is for ordinary `rlm.spawn` children in daemon-backed Prime, not the top-level inference model, daemonless print mode, Decision children, or factory contracts. Model and reasoning configuration stay on the Petal side. Images, Prime tree rewrites, and reverse calls into Prime's agent tools are not supported.
- Prime does not grant ACP permission requests or forward its own terminal, filesystem, or MCP tools. Petal and its adapters still run with your local account, working directory and their configured permissions; this is not a sandbox. Use a trusted binary, routes you intend to use, and a scratch worktree for initial tests. Only delegate content that you are allowed to send to the external provider.

## Provider-free verification

```bash
cargo test --locked -p pa-daemon --lib petal::tests
PA_TEST_PETAL_BIN=/absolute/path/to/petal \
  cargo test --locked -p pa-daemon --lib real_petal_preserves -- --ignored
```

The first command uses a deterministic ACP subprocess to exercise streaming, permission refusal, cancellation and replay filtering. The second runs the actual Petal executable with an isolated fake ACP account, including a fresh connection to the same conversation. Neither needs vendor credentials.
