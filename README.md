# agent-orchestrator

[![CI](https://github.com/SUJALSPATEL/agent-orchestrator/actions/workflows/ci.yml/badge.svg)](https://github.com/SUJALSPATEL/agent-orchestrator/actions/workflows/ci.yml)

Orchestrates between agents and assigns tasks according to effort and cost.

`router` runs on your own machine. You describe a change; it chooses among the coding
agents you already have (Claude, Codex, any ACP agent, any OpenAI-compatible model, or
yourself), lets one of them work in an isolated copy, runs your tests, has a different agent
review the result if it is risky or in doubt, and waits for your approval before touching
your branch.

```
classify → one agent plans and implements → test ⇄ repair → (review) → your approval → integrate
```

- **Your branch is safe.** Work happens in a separate copy and is merged only after you
  approve that exact content. If your branch has moved on, the combination is checked first and
  needs a new approval. The program never force-resets, stashes or cleans your files, and
  pushes nothing unless you approve a change with `--pr`.
- **Checks decide, not claims.** Your tests run before and after the change, so old failures
  are not blamed on it and new ones are. Editing the tests or how they are run does not help:
  the original ones run too, and you are told. Failures go back to the agent a limited number
  of times.
- **Costs are honest.** Charges, estimates, subscription use and unknown prices are kept
  apart.
- **Runs survive.** Everything is stored in SQLite; an interrupted run can be resumed.

## Install

You need [Rust](https://rustup.rs) 1.90 or newer and Git. The Claude and Codex agents and the dashboard also
need Node.js 22.18 or newer.

```sh
git clone https://github.com/SUJALSPATEL/agent-orchestrator.git
cd agent-orchestrator
npm ci --prefix workers/node --omit=dev --omit=optional
npm ci --prefix dashboard
npm run build --prefix dashboard
cargo build --release
```

The program is `target/release/router`. Keep it inside this directory and add that directory
to `PATH`: it finds `workers/node` relative to itself. If you move it, set
`runtime.node_worker` in the configuration.

`--omit=optional` skips the copies of Claude Code and Codex bundled with their SDKs. The
worker uses the `claude` and `codex` programs you have installed and signed in to.

## Use

```sh
router init                     # find installed agents and choose which to allow
router doctor                   # check the setup, with a fix for each problem

cd your-project
router run "Fix the crash when the basket is empty"
router serve                    # dashboard on 127.0.0.1

router run --issue 12           # work on a GitHub issue
router approve 1a2b3c4d --pr    # open a pull request instead of merging here
```

| Command | Purpose |
|---|---|
| `run TASK` | Start; `--plan`, `--review`, `--profile economy`, `--role reviewer`, `--agent codex`, `--assign reviewer=claude`, `--max-cost 2` |
| `runs`, `inspect`, `logs -f`, `diff` | Look at runs |
| `approve`, `revise -m "..."`, `reject` | Decide about a plan or a finished change (`approve --accept-concerns` if the checks leave doubts) |
| `resume`, `cancel`, `clean`, `prune` | Continue (`--max-cost 5` raises the limit), stop, remove finished workspaces, or delete old history |
| `agents`, `providers`, `stats`, `doctor` | Availability, cost and reliability |
| `quota` | How much of your Claude and Codex limits is used up |
| `config`, `config path`, `config trust` | Show settings, or accept a project's settings |

Add `--json` for scripts. `run` exits with 0 when it finished or is waiting for you, 2 when it
needs attention, 130 when cancelled and 1 for errors. `approve` exits with 2 if the change was not
integrated after all, for example because the branch moved.

`--issue` and `--pr` use GitHub's own program, [`gh`](https://cli.github.com), which you have
to install and sign in to. Tested with a stand-in, not yet with the real one.

## Profiles

| Profile | Behaviour |
|---|---|
| `economy` | Cheapest suitable agent; Claude only after repairs fail |
| `balanced` | Default: one agent plans and implements (Codex if enabled); another reviews what is risky or in doubt |
| `claude-led` | Claude plans, cheaper agents implement, Codex reviews |
| `critical` | Exploration, a plan you approve, strongest agents, mandatory review |

## Documentation

- [Configuration](docs/configuration.md)
- [Agents: what is supported, and what has been tested](docs/agents.md)
- [Security: what is protected and what is not](docs/security.md)
- [Isolation: worktrees, containers, and what each protects](docs/isolation.md)
- [Architecture and development](docs/architecture.md)
- [Benchmarks: is a workflow better than one strong agent?](workers/python/README.md#benchmarks)
- [Worker protocol](protocol/worker-v1.md) and [Python workers](workers/python/README.md)
