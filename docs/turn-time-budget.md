# Give one task a time budget

Use `/persist 30m Kick the tires on this migration and report what you verified.` in a native daemon-backed Prime session. Entering `/persist` prefills a draft, not a new mode. Durations use whole seconds, minutes or hours (`15s`, `30m`, `2h`), from one second to two hours. The clock starts when the task is picked up, not while it waits in the queue. The time budget is a ceiling, not a minimum; the driver can finish early.

The model gets an absolute UTC deadline and can use its normal tools to check the time. The TUI shows the remaining time, including after a client reattaches to the same live worker. A human steer that actually interrupts this task at a tool boundary inherits the deadline; a later follow-up does not. Cancel the task with the usual stop action. Pause an active `/goal` and turn off `/autonomous` before starting; this command does not start another loop when the driver finishes.

Expiry stops the foreground turn through Prime's cancellation path and preserves the transcript and files already written. It does not roll back edits or cancel separately launched background jobs or subagents. Detaching the TUI is not a worker restart: interrupted tasks are not replayed after a worker dies. This is a Prime-side time budget, not a provider reasoning mode; provider configuration, existing permissions and tool availability are unchanged.
