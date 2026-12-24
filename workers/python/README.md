# Python workers and benchmarks

Optional: the orchestrator does not need Python. Requires Python 3.12 and
[uv](https://docs.astral.sh/uv/); run `uv sync` here first.

## Workers

`agent_router` implements the [worker protocol](../../protocol/worker-v1.md). An agent is a
class with two methods:

```python
from agent_router import Agent, Context, Offer, Outcome, RunParams, serve


class Hello(Agent):
    id = "hello"

    async def probe(self, options):
        return Offer(id=self.id, available=True, detail="Ready")

    async def run(self, params: RunParams, context: Context) -> Outcome:
        context.text("working")
        return Outcome(text="done")


serve(Hello())
```

Ask with `context.may_read`, `may_write` and `may_run` before acting. The included example,
`repo-map`, explores a repository offline and without a model:

```toml
[agents.repo-map]
enabled = true
adapter = "worker"
command = "/path/to/workers/python/.venv/bin/router-worker"  # Scripts/router-worker.exe on Windows
roles = ["explorer"]
cost_tier = "free"
strength = 1
options = { capabilities = ["read_only_mode"] }
```

The table name must equal the agent's `id`.

## Benchmarks

`router-bench` gives the same tasks to several agents or profiles and grades the results with
checks the agents never see. **It uses your real agents and therefore costs money or
subscription usage.**

```sh
uv run router-bench suites/basics agent:codex profile:economy --repeat 3 --output results.jsonl
```

A suite is a directory with `suite.toml` and, per task, `repo/` (the starting point) and
`grading/` (files added before the check). Results vary between attempts: use `--repeat`, and
do not draw conclusions from a handful of attempts.
