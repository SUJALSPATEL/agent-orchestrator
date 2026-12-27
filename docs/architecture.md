# Architecture

| Part | Responsibility |
|---|---|
| `crates/router-core` | Types, configuration, state machine, routing, permission policy, redaction. No I/O |
| `crates/router-store` | SQLite: runs, steps, tests, decisions, event log, leases, statistics |
| `crates/router-workspace` | Processes, directories for agents and checks, git |
| `crates/router-providers` | OpenAI-compatible client |
| `crates/router-agents` | Agent adapters: ACP, workers, model loop, manual |
| `crates/router-engine` | The workflow, approvals, integration, diagnostics |
| `crates/router-server`, `crates/router-cli` | Clients of the engine, without business logic |
| `workers/node` | Claude Agent SDK and Codex SDK |
| `workers/python` | Python worker library and benchmarks |
| `dashboard` | React application, compiled into release builds of `router` |

**Events are the only live feed.** Each state change and agent event is appended to SQLite.
The CLI and the WebSocket API read from there, so a run started in a terminal appears in the
dashboard.

**Leases.** The process driving a run renews a lease and may write only while it holds it. If
the process dies, the lease expires after 20 seconds and the run is shown as interrupted.

**Approval is tied to content.** The git tree that passed the checks is recorded; if the
worktree changes afterwards, approval is refused until it is checked again.

**Two directories per run.** Agents write in one, checks run in the other. Each has a `.git`
of its own that shares the objects of your repository, so git works there, but the program
compares files through your repository and an index that agents are not told about. The
complete output of failed checks is in `.git/check-logs` of the agents' directory.

**Routing uses results, not claims.** Every session is stored with what became of it: checks,
review, your decision, integration. `router-core::routing` turns the most similar ones into a
score, and says nothing about an agent with fewer than five.

**Checks are fixed before the change.** The commands, the files that define them and the
results on the starting commit are stored in the database, out of reach of agents. If a change
edits existing tests or their configuration, `router-workspace::integrity` composes a tree of
the new code with the original tests, which is checked as well. `router-core::verification`
turns all observations into one result.

**What arrives is what was checked.** The target branch only ever moves forward to a commit
whose content was checked. If it has newer commits, the merge is made and checked in the
checking worktree, and the approval, which was for another state, has to be given again.

**Where time goes.** On Windows 11 the program starts in 40 ms and adds about 4 seconds to a
run and 2 to an approval, nearly all of it for starting git (about 80 times). Copying the files
of the repository adds 3 seconds per 5000 files. The checks of the project and the agents take
far longer than that, which is why results from before a change are reused.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

cd workers/node   && npm ci && npm run typecheck && npm test
cd dashboard      && npm ci && npm test && npm run build
cd workers/python && uv sync && uv run ruff check . && uv run pytest
```

No test needs an account or a paid API; agents and providers are replaced by local fakes.
In debug builds the dashboard is read from `dashboard/dist` at run time. For live reloading,
run `router serve` and `npm run dev` in `dashboard`, then open the printed address with
port 5173 instead.

To add an agent, prefer configuration (`acp`, `model` or `worker`) over a new adapter.
`dashboard/src/types.ts` mirrors the Rust types and must be changed with them.
