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
checks the agents never see. The question is whether a workflow gives a better accepted change
for less of your subscriptions and your time than one strong agent.

```sh
# Free: does every task tell right from wrong, and does the whole chain work?
uv run router-bench check suites/history --sources ~/projects
uv run router-bench run suites/history replay:solution replay:nothing --sources ~/projects

# Uses your real agents, and therefore money or subscription usage. Start with one task.
uv run router-bench run suites/history direct:claude direct:codex profile:economy \
  profile:balanced profile:claude-led --task exact_numbers --sources ~/projects \
  --output results.jsonl
uv run router-bench report results.jsonl
```

| Variant | Meaning |
|---|---|
| `direct:NAME` | the agent alone: one attempt, no plan, review or repairs |
| `profile:NAME` | the workflow with this profile |
| `agent:NAME` | the default profile, with this agent in every role |
| `replay:solution`, `replay:nothing` | no agent: the known solution or nothing at all, which have to succeed and to fail |

`direct` with your strongest agent is what a workflow has to beat. If it is as good, prefer it.

| Suite | Contents |
|---|---|
| `basics` | two small tasks to check a setup |
| `engineering` | a failure that was there before, a cause that others share, a test that has to change |
| `history` | 13 changes that were made to [Skimroom](https://github.com/SUJALSPATEL/Skimroom); needs a clone with its packages installed |

### What is measured

- *Correct*: the hidden checks pass. Cost, sessions and tokens are per correct result, so
  failed attempts make the others more expensive.
- *Wrong but vouched for*: the router's own checks accepted a result that is wrong.
- *Correct without help*: right, and the router had no doubt that a person has to decide on.
  A right change that edits tests which stated the old behaviour is not among these, because
  the router asks about it.
- *Subscriptions*: how much of each window was used up from before to after an attempt, if the
  provider says so. Whatever else uses the account at that time is included, small
  tasks may not show, and Claude's windows are only known once an attempt with Claude has
  reported them. Do not work with the same accounts meanwhile.
- The time a person spends reading and deciding is not measured. Note it yourself.

The report says when the results are too few to tell variants apart, which is the normal case
below some dozens of attempts, and refuses to combine results from different suites, versions
or systems. A single run per task proves nothing about savings; use `--repeat` for the tasks
that matter. No results are published here, because none have been collected yet.

### Your own history

A suite is a directory with `suite.toml`. A task taken from a commit of your project says a lot
more about your work than an invented one:

```toml
visible = [["npm", "test"]]          # the project's own checks, which the router runs

[[tasks]]
name = "exact_numbers"
category = "bugfix"
prompt = "What the issue said, including everything that the tests insist on."
check = ["npx", "vitest", "run", "test/numbers.test.ts"]   # decides in the end

[tasks.source]
repository = "my-project"            # a clone below --sources
commit = "0123456789abcdef0123456789abcdef01234567"
tests = ["test/numbers.test.ts"]     # files of that commit, added after the agent is done
dependencies = ["node_modules"]      # copied from the clone, not installed anew
```

Agents get the files from before the commit as a new repository, without the history that
contains the solution. They could still find it on the network, or elsewhere on this computer
if their own restrictions let them read there. Without `source`, a task has the directories
`repo/` (the starting point), `grading/` (files added before the check) and `solution/` (files
that solve it).
