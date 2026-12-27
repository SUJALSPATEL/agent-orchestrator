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

# Free: may a real agent start here? Says what is missing.
uv run router-bench ready suites/history direct:codex --task exact_numbers --sources ~/projects

# Uses your real agent, and therefore money or subscription usage. Start with one task.
uv run router-bench run suites/history direct:codex --task exact_numbers --sources ~/projects \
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

### Isolation

A real agent only starts in a container, and only if `ready` finds nothing wrong. There is no
option to go without. The own sandbox of an agent is not enough: that of Codex for Windows
restricts writing but not reading, so an agent could open your clone with the solution, the
hidden tests and the results of earlier attempts.

| Process | Runs | Can see |
|---|---|---|
| router, grading logic | on your computer | everything; it runs no code that agents wrote |
| agent | in a container, without root rights | the workspace, the start commit as only history, tools, its own sign-in |
| visible checks | in a container each, without network | a copy of the workspace |
| hidden check | in a container of its own, after the last agent ended | a copy of the result and the hidden tests |

Nothing else of your computer is mounted. The packages come from an image, not from your clone.
An agent's network has one exit, which only leads to the hosts of its provider, because the
project with its solution may be public.

`ready`, and `run` before each attempt, look at the following. What cannot be shown counts like
what does not hold, and each record keeps the answers in `readiness`:

- the version and the specification of the task are the frozen ones;
- the workspace holds the files of the base commit, one commit, and nothing else;
- the agent is supported, its image fits this repository and the task, it is signed in with a
  subscription, and connections to its provider can be opened;
- the router's effective configuration starts nothing on your computer;
- a process in the very same container cannot reach canary files, your clone, the hidden tests,
  your home directory, links that lead out, later commits or other hosts;
- nor can the agent's real program, which a stand-in for the model tells to run that search.
  This costs nothing.

To prepare it, with Docker running (Docker Desktop with WSL on Windows):

```sh
uv run router-bench image suites/engineering --plan   # is there enough space?
uv run router-bench image suites/engineering          # downloads about 0.3 GB, fills 1.7 GB
uv run router-bench login codex                       # once; Codex' own sign-in
uv run router-bench ready suites/engineering direct:codex
```

The sign-in is Codex' own, in a Docker volume. The one on your computer is neither read nor
copied. [Isolation](../../docs/isolation.md) says how it is handled, what the commands do, how much
space they need, and what to expect on Windows. No model takes part in `ready`, so whether the
provider accepts the sign-in shows only in the first run.

| Agent | Secure runs |
|---|---|
| Codex | supported once the image is built, the sign-in is done and `ready` passes |
| Claude | not supported, and refused; [what is missing](../../docs/isolation.md#claude-in-a-container) |
| all others, and profiles that use them | refused |

What remains:

- A container shares its kernel with others (on Windows and macOS, inside of a virtual machine).
  It is not made for code that attacks the kernel.
- An agent's commands can read the sign-in in its volume, but can send it to its provider only.
  If it appears in the files of an attempt, nothing of them is kept.
- A model may remember a public project. No container helps against that.
- `check` and `replay` run the project's own code from your clone on your computer; add
  `--isolated` to a replay to try the containers.

### Versions

What a suite asks for is frozen in its `specifications/`: prompts, checks, criteria, base
commits, and the hashes of all start files and hidden tests. Records name the version and the
fingerprint, and the report never adds up different ones. Whoever changes a task raises its
`version` and that of the suite and runs `router-bench freeze`; stored versions never change.

`history` is at version 3. Version 1 demanded two things that nobody could know. Until version
2, four tasks left out some of what they ask for, and one demanded a certain way of doing it. See
[REQUIREMENTS.md](suites/history/REQUIREMENTS.md). Earlier results stay as they are, and nothing is
appended to their files.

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
below some dozens of attempts, and refuses to add up results from different suites, versions,
router builds, systems or kinds of isolation. A single run per task proves nothing about savings; use `--repeat` for the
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
contains the solution. Go through each assertion of the hidden tests: does the prompt or the
project say it? What neither says can be taken out with `[[tasks.amendments]]`, with a reason,
as in `history`. Then freeze the version.

Without `source`, a task has the directories
`repo/` (the starting point), `grading/` (files added before the check) and `solution/` (files
that solve it).
