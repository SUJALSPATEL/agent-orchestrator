# Agents

Status as of December 2026. Real products were tried on Windows 11 only; the automated tests also
pass on Linux and macOS.

| Agent | Adapter | Status |
|---|---|---|
| Codex | `codex-sdk` | **Verified** with the real product: implementing (codex-cli 0.172, SDK 0.180) |
| Claude | `claude-sdk` | **Verified** with the real product: implementing and reviewing (Claude Code 2.1.358) |
| Freebuff, or any other tool or person | `manual` | **Verified** end to end: brief, resume, checks, approval |
| `repo-map` Python worker | `worker` | **Verified** end to end |
| Local models through Ollama | `model` | **Verified** with the real product: implementing and starting a review (`qwen3.5:4b`) |
| Other OpenAI-compatible endpoints (DeepSeek, AgentRouter and others) | `model` | Tested against a local mock server only |
| GitHub Copilot CLI | `acp` | Protocol tested with a fake ACP agent; **not** with Copilot, which was not installed |
| Antigravity CLI | `acp` | As Copilot: **not** tested with the real product |

`router doctor` and `router agents` show what works on your machine. They never send a prompt.

## Claude

Uses the Claude Agent SDK with the `claude` program you installed. Every tool call is checked
against the permission policy. Settings, hooks and plugins of the repository are not loaded.

The dollar figure Claude reports is an estimate at API prices, also when you use a
subscription, and is shown as an estimate. Check that your plan and Anthropic's terms allow
the way you use it; nothing here extends or bypasses a plan's limits. To pay per use, set
`ANTHROPIC_API_KEY`.

## Codex

Uses the Codex SDK with the `codex` program you installed. Codex does not ask before each
action, so its own sandbox is the limit: read-only, or writing inside the worktree, without
network unless `permissions.network` is set.

## ACP agents (Copilot, Antigravity and others)

Any agent speaking the [Agent Client Protocol](https://agentclientprotocol.com) over standard
input and output can be added:

```toml
[agents.my-agent]
adapter = "acp"
command = "my-agent"
args = ["--acp"]
pass_env = ["MY_AGENT_TOKEN"]
enabled = true
```

`model` selects one of the models the agent offers over ACP. If it does not offer that model,
the step fails with the list of those it has, instead of quietly using another.

Permission requests are answered from the policy. An agent that acts without asking cannot be
stopped by it, so ACP agents are not offered read-only roles by default.

- **Copilot:** install [Copilot CLI](https://docs.github.com/en/copilot/how-tos/copilot-cli)
  and sign in by running `copilot` once. GitHub calls its ACP support a public preview. It
  documents that the tools of a session can only be limited when the server starts, so this is
  what makes it usable for reading roles such as reviews (not tried with the real product):

  ```toml
  [agents.copilot]
  enabled = true
  options = { read_only_args = ["--available-tools=view"] }
  ```
- **Antigravity:** needs its CLI (`agy`), not only the desktop app; sign in with
  `agy acp --login`. Google documents `agy acp` for any ACP client, but posts in
  [Google's forum](https://discuss.ai.google.dev/t/can-a-local-ai-coordinator-launch-the-official-antigravity-cli-with-subscription-sign-in/186246)
  contradict each other on whether a consumer subscription may be driven by another tool.
  Check the current terms before enabling it; an API key (`GEMINI_API_KEY`) is the
  alternative mentioned there.

## Local models (Ollama)

See [Configuration](configuration.md) for the settings. Ollama gives a model a small context by
default, which silently cuts off the conversation: set `OLLAMA_CONTEXT_LENGTH` to 16384 or more
and `context_tokens` in the agent's options below that.

Expect little of small models. In a single pass over three small tasks, `qwen3.5:4b` on a laptop
GPU solved one, overlooked half of the second and ran out of time on the third. That is too
little to judge the model by, but the checks matter more the weaker the agent is.

## Manual handoff (Freebuff)

Freebuff has no documented programmatic interface, so it is not automated. The run writes a
brief and pauses. Do the work in the given worktree with any tool, then `router resume`. The
result is tested and reviewed like any other.

## Your own worker

A program in any language can be an agent by speaking the
[worker protocol](../protocol/worker-v1.md). [workers/python](../workers/python/README.md)
contains a small library and a working example.
