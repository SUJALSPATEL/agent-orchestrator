# Worker protocol, version 1

The Rust engine starts a worker as a child process to run agents whose SDK is not
available in Rust. A worker reports what happens and asks before acting. It never
decides what a workflow does next.

Existing workers: `workers/node` (Claude, Codex) and `workers/python` (extension
runtime). To add your own, configure an agent with `adapter = "worker"`.

## Transport

JSON-RPC 2.0 over standard input and output, one message per line, UTF-8. Standard
output carries only protocol messages; anything else belongs on standard error, whose
last lines are shown when the worker fails. The worker exits when its input closes.
One process serves one run.

## Host to worker

### `initialize` (request)

| Parameter | Meaning |
|---|---|
| `protocolVersion` | `1` |
| `agent` | Agent the host intends to use |
| `options` | The agent's `options` table from the configuration |
| `host` | `{name, version}` |

Result: `{protocolVersion, worker: {name, version}, agents: [offer]}`, where an offer is

| Field | Meaning |
|---|---|
| `id` | Agent name; must match the requested one |
| `available` | Whether it could run now |
| `version` | Version of the underlying tool, or `null` |
| `authenticated` | `true`, `false`, or `null` if unknown |
| `detail` | One sentence for the user: what was found, or how to fix it |

The host disconnects if `protocolVersion` differs from its own.

### `agent/run` (request)

| Parameter | Meaning |
|---|---|
| `agent`, `options` | As above |
| `prompt` | The complete brief |
| `cwd` | Absolute path of the isolated worktree |
| `access` | `"read_only"` or `"write"` |
| `model` | Model override, or `null` |
| `resumeSession` | `sessionId` from an earlier run to continue, or `null` |
| `maxCostUsd` | Remaining budget, or `null` |
| `network` | Whether network tools are permitted |

Result:

| Field | Meaning |
|---|---|
| `text` | Final answer |
| `error` | Absent on success, otherwise `{kind, message}`; kinds are `auth`, `budget`, `cancelled`, `unavailable`, `failed` |
| `sessionId`, `model` | If known |
| `usage` | `{inputTokens, outputTokens, cachedTokens}`; leave out what is unknown, never send a guess. `cachedTokens` is a part of `inputTokens` |
| `estimatedCostUsd` | The agent's own estimate, if it has one |

An agent failure is a result with `error`, so that usage is still reported. JSON-RPC
errors are for protocol problems.

### `agent/cancel` (notification)

Stop the current run and answer `agent/run` promptly. The process is ended after a few
seconds.

## Worker to host

### `agent/event` (notification)

`{type: "session", id}`, `{type: "text", text}`, `{type: "thought", text}` or
`{type: "tool", name, detail}`. Text may arrive in fragments.

### `permission/request` (request)

One of `{action: "read", path}`, `{action: "write", path}`, `{action: "shell", command}`,
`{action: "network", target}` or `{action: "other", name}`.
Result: `{allowed, reason}`. The answer is binding. Unknown actions are refused.

## Compatibility

Receivers ignore unknown fields and event types. Anything else is a new version.
