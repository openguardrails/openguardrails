# OpenGuardrails roadmap

The framework is in place. Our priority is to make the existing gateway,
guardrails, permissions, sandboxes and Edge agent work reliably together.

## Next up

### Test your agent

- Run your own agent on everyday tasks in an isolated environment and show where it
  goes further than you asked.
- Judge each run by what actually happened, and report how often it happened.
- Turn on the matching protection, run the same task again and compare.

### Make tool approvals predictable

- Show which rule matched, who can approve the request and when approval expires.
- Test retries, duplicate requests and restarts so a one-time approval can only
  authorize the reviewed call once.
- Make it clear when an agent proposes a tool call and when an MCP server
  actually runs it. Show both decisions in the activity log.

### Improve policy accuracy

- Expand regression tests for secrets, personal data and prompt injection in
  streamed responses and tool results. Include ordinary requests that should pass.
- Let operators trace a finding back to the matching policy and test a correction
  against the same input before deploying it.

### Make experimental sandboxes easier to operate

- Check runtime prerequisites before launch and report how to fix missing dependencies.
- Test timeouts, resource limits and cleanup after interrupted runs.
- Show which files and network connections a command can access before it runs.

## Ongoing work

| Area | What we will check |
| --- | --- |
| Gateway | Streaming, tool calls and structured output keep working across provider updates and retries. |
| Edge | Operators can tell which applications and MCP servers are connected, which policy applies and when a device last synced. |
| Performance | Repeatable benchmarks track throughput and tail latency with policies enabled. |
| Upgrades | Existing policies and permissions keep their behavior after an upgrade. Release notes explain any required changes. |

## Help set priorities

[Open an issue](https://github.com/openguardrails/openguardrails/issues/new)
with the version, integration, expected outcome and what happened instead.
A small example with synthetic data helps us turn a report into a regression test.
Please remove credentials and private prompts.
