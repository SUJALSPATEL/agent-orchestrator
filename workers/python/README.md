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
uv run router-bench report results.jsonl              # each invocation by itself
uv run router-bench report results.jsonl --together   # added up, if they are comparable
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

An *accepted change* needs all of the following. None of them makes up for another, and what
is not known counts as missing:

| Field of a record | Question |
|---|---|
| `agent_reported_success` | Did the last session that changed files end without an error? |
| `hidden_tests_pass` | Do the hidden checks accept the result? `null`: they were not run |
| `original_tests_pass` | Does what passed before still pass, by the tests from before the change? |
| `regressed` | Does something that worked no longer work? |
| `integrity` | Was the change judged by unaltered checks: `intact`, `altered` or `unknown`? |
| `verification` | The router's conclusion from the checks that it could see |
| `approval` | `automatic`: approved by the benchmark, because the router had no doubts. `refused`: a person would have to decide, or it could not be integrated |
| `human_approved` | Always `null`, because nobody is asked; for your own judgement later |
| `integrated` | Did the change arrive in the repository? |

A right change that edits tests which stated the old behaviour passes the hidden tests and is
not accepted, because the router asks a person about it.

*Wrong but vouched for* counts results that the router's checks accepted and the hidden ones
did not.

### What it costs

- `usage` has one entry for each session with its agent, provider, model, tokens and cost. The
  totals of a record are sums of these. A continued session has several entries that share a
  `session_id`; each states only what was added.
- Input tokens include `cached_tokens`, which cost less. Output tokens are separate.
- *Charged* is what a provider stated. *Estimated* is a price list applied to the tokens, by
  the agent or by you: with a subscription nobody charges it. Sessions without a price are
  counted and named; they are not free.
- Subscription windows are read before and after an attempt. The difference includes whatever
  else used the account at that time and cannot be divided among sessions, and Codex
  rounds to whole percents. *Unknown* means that there were not two readings of one window:
  Claude states its windows only during a session.
- The time a person spends reading and deciding is not measured. Note it yourself.

### Records

With `--output`, records are only ever appended. Each invocation starts with its conditions,
among them a hash of the router program, and has a `benchmark_id` that its attempts repeat;
`run_id` is the router's run. The changes and all results of the checks are kept next to the
file, in `results-evidence/<attempt_id>/`. They contain your code.

Records of the first version have no `format` field and stay readable. They did not record
sessions, cached tokens, or most of the questions above, which are shown as unknown. Zero
costs in them are taken for unknown, and one invocation is told from the next by the lines
with conditions. Their verdict `inconclusive` can be wrong: that version took a test that
Vitest had not mentioned for one that failed.

The report says when the results are too few to tell variants apart, which is the normal case
below some dozens of attempts, and refuses to add up results from different suites, router
builds or systems. A single run per task proves nothing about savings; use `--repeat` for the
tasks that matter. No results are published here: one task tried once is not one.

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
