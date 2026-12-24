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
uv run router-bench run suites/engineering direct:codex profile:economy profile:balanced \
  --repeat 5 --output results.jsonl
uv run router-bench report results.jsonl
```

| Variant | Meaning |
|---|---|
| `profile:NAME` | the workflow with this profile |
| `agent:NAME` | the default profile, with this agent in every role |
| `direct:NAME` | the agent alone: one attempt, no plan, review or repairs |

`direct` with your strongest agent is what a workflow has to beat. What counts is the cost,
sessions, tokens and time per *correct* result, so failed attempts make the others more
expensive. "Wrong but vouched for" counts results that the router's own checks accepted and
the hidden ones did not. The report says when the results are too few to tell variants
apart, which is the normal case below some dozens of attempts, and refuses to combine
results from different suites, versions or systems.

| Suite | Contents |
|---|---|
| `basics` | two small tasks to check a setup |
| `engineering` | a failure that was there before, a cause that others share, a test that has to change |

A suite is a directory with `suite.toml` and, per task, `repo/` (the starting point),
`grading/` (files added before the check) and `solution/` (files that solve it, only used to
test the suite itself). `visible` in `suite.toml` states the project's own checks, which the
router runs. These suites are small and written for this project: they show
whether a setup works, not how good a model is. Add tasks from your own repositories to
learn something about those. No results are published here, because none have been
collected yet.
