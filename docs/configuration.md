# Configuration

Settings are TOML, merged key by key in this order:

1. [built-in defaults](../crates/router-core/src/defaults.toml)
2. your global file (`router config path` prints where it is)
3. `.router/config.toml` in the repository, **only after** you accept it with
   `router config trust`. It must be accepted again whenever it changes, because it can
   define commands to run.

Unknown keys are errors, so typing mistakes are noticed. `ROUTER_CONFIG_DIR` and
`ROUTER_DATA_DIR` move the global file and the data. `ROUTER_LOG=debug` prints diagnostics.

## Agents

```toml
[agents.codex]
enabled = true            # allows repository contents to be sent to it
model = "..."             # optional; otherwise the agent's own default
cost_tier = "subscription" # free, subscription, low, medium, high
strength = 4              # 1 to 5, used for ranking
roles = ["implementer"]   # optional restriction
```

Roles are `explorer`, `planner`, `implementer`, `debugger`, `reviewer`, `summariser` and
`general`. [Agents](agents.md) describes each adapter.

## Model providers

Any OpenAI-compatible endpoint can power the built-in agent:

```toml
[providers.agentrouter]
base_url = "https://your-endpoint.example/v1"
api_key_env = "AGENTROUTER_API_KEY"   # the variable's name, never the key

[agents.deepseek]
adapter = "model"
provider = "agentrouter"
model = "the-model-id-your-endpoint-uses"
enabled = true
cost_tier = "low"

[pricing."the-model-id-your-endpoint-uses"]   # optional; without it, cost is "unknown"
input_per_mtok = 0.0
output_per_mtok = 0.0
```

A local Ollama server works the same way, without a key:
`base_url = "http://127.0.0.1:11434/v1"`. The model must support tool calls. Further
provider keys: `timeout_secs`, `streaming`, `tools`, `headers`, `extra_body`.

`options = { context_tokens = 100000, max_turns = 80 }` on such an agent are the defaults. Every
turn sends the whole conversation again, so once it exceeds `context_tokens` (estimated), the
oldest tool results are dropped from it. Set it below what your model accepts.

Temporary failures are retried, and so are replies that break off. If the provider asks for a
wait of over a minute, or reports that your credit is used up, the next suitable agent takes
over instead.

## Checks

```toml
[verify]
setup = [["npm", "ci"]]        # a new worktree has no installed dependencies
commands = [["npm", "test"]]   # all must pass
```

Without `commands`, tests of Rust, Go, Node and pytest projects are detected. With no checks
at all, a run is clearly marked as unverified. `router init --project` writes this file.

The commands are read from the commit a run starts from, not from what an agent leaves
behind. They also run once before the first agent starts; `baseline = false` under `[verify]`
turns that off for very slow suites, at the price of not knowing which failures are new.
If all of them passed within the last 24 hours on exactly the same content, with the same
commands, settings, programs, Python packages and environment variables, that result is used
again. Dependencies must be fixed by a lock file for that. If the change then fails, the checks
are repeated without it before anything is concluded. What cannot be seen, such as the content of
a database, is not taken into account; `reuse_baseline = false` turns this off.
Checks run in a worktree of their own next to the agents' one, so expect a second copy of
installed dependencies and build output until the run ends.

The result is one of:

| Result | Meaning |
|---|---|
| passed, fixed | Everything passes; `fixed` if something failed before |
| pre-existing failures | Only what already failed still fails |
| failed, regression | Something new fails; `regression` if it is known to have worked before |
| flaky | The same check failed and then passed on the same code |
| inconclusive | The checks ran, but do not settle whether the change is right, or it is unknown which tests ran |
| compromised | It passes only with the edited tests or test configuration, or runs fewer tests |
| unverified | There are no checks |

After a flaky, inconclusive or compromised result, or if a change deletes or weakens tests,
alters the test configuration or continuous integration, or contains files that git would
leave out, integrating needs `router approve <run> --accept-concerns`.

Single tests are recognised in the output of cargo, go, pytest, unittest, `node --test`, Jest,
Vitest, Mocha and TAP. Other tools are judged by exit code and error messages alone. That
counts as passed only for `commands` that you configured; for a detected one the result is
inconclusive.

A runner that says how many tests passed without naming each one does not prove that the same
tests ran, and the result is inconclusive as well. Vitest, Jest, unittest and go are therefore
asked to name them, with `--reporter=verbose`, `--verbose` or `-v`, unless your command or
`package.json` script chooses a format of its own or consists of several commands. In that
case choose one that names every test. A name that is missing from such a partial list counts
neither as a failure nor as a success.

Edits are recognised in the usual test folders and file names, inside of Rust
source files, and in the configuration of common runners. If tests were edited, the original
ones are run against the new code as well. Adding tests to an existing file needs no special
approval if the original ones still pass; an expectation that changed always needs a person.

`router --json inspect` keeps apart what `status` sums up:

| Field of `verification` | Question | `null` |
|---|---|---|
| `original_tests_pass` | Does everything that passed before still pass, by the tests from before the change? | not known |
| `regressed` | Does something that worked no longer work? | not known, for instance because an expectation was edited |
| `integrity` | Was the change judged by the same checks: `intact`, `altered` or `unknown`? | result of an earlier version |

## What agents get to read

An agent that repairs a failed check gets an excerpt: messages about failures with their
surroundings, without repeated lines. The complete output, without secrets, is in
`.git/check-logs` of its directory, and the brief says so. The brief never contains it.

[Skimroom](https://github.com/SUJALSPATEL/Skimroom) can condense the output first:

```toml
[context]
skimroom = "C:/path/to/Skimroom"   # a built copy, with dist/index.js
```

It runs on this computer. The run notes how much smaller the output became. If it fails, you
are warned and the output is used as it is.

## Profiles

```toml
default_profile = "mine"

[profiles.mine]
description = "Cheap, always reviewed"
explore = "never"         # never, auto, always
plan = "auto"
plan_approval = "auto"
review = "always"
max_repairs = 2           # after failed checks
max_review_repairs = 1    # after requested changes
cost_weight = 2.0         # higher prefers cheaper agents
avoid = ["claude"]        # unless named explicitly or in escalation
escalation = ["claude"]   # one last attempt when repairs are used up
max_cost_usd = 3.0

[profiles.mine.roles]
implementer = ["codex", "deepseek"]   # best first
```

Without further settings, one agent plans and implements in a single session. With `auto`,

- a **planner** comes first if the task is risky and not trivial, or a large redesign; you
  then approve its plan. `router run --plan` asks for one in any case.
- a **reviewer** is started after the checks if the change itself calls for it: it touches a
  sensitive area, a database schema, the build or CI; it is very large; two smaller signs
  come together (dependencies, something public changed, no test, many folders); the checks
  leave doubts; tests were edited; or it took repeated repairs. `router run --review` asks
  for one in any case.
- an **explorer** comes first if the task is complex.

Neither the task's wording nor an agent can lower the risk found in a change. If a reviewer
requests changes and automatic repairs are used up, or if a risky change was reviewed only by
its own author, approving needs `--accept-concerns`.

The estimate for a task comes from the
wording of the task, the files it names, how many folders they are spread over, whether they
are in a sensitive area (such as `auth` or `migrations`) or change often, and whether there
are working checks. It is made without a model, and every reason is shown. The length of the
description plays no part. `--complexity` and `--risk` replace it with your own judgement.

Among agents that can do the work, preference, strength, price, past results and the use of
their [subscription](agents.md#subscription-limits) decide. A result is good if the checks
passed or you accepted the change, and bad if the checks failed, or you rejected it or asked
for changes. An agent merely saying it is done counts for nothing, nor does a session that
failed because of a limit, a sign-in or the network.

The most similar results count of which there are at least five: the same kind of task in this
repository, then the same kind and complexity, the same kind, and finally all in that role.
Results of another model than the configured one are left out. An agent with fewer results is
assumed to be like the others. With enough of them,

- a preference in the profile is ignored if the agent's work mostly did not hold up,
- the most expensive agents lose points for work that is neither complex nor risky, if a
  cheaper one is known to be reliable for it.

Both use the cautious end of an 80% confidence interval: 4 good ones of 5 are not enough to
call an agent reliable, 18 of 20 are. `router stats` shows the numbers.

## History

Everything is kept until you say otherwise:

```toml
[history]
keep_output_days = 14   # what agents and checks printed; results and costs stay
keep_days = 180         # whole runs
keep_runs = 500
max_mb = 500
```

This is applied when a run or the server starts, and by `router prune` (`--dry-run` lists what
`keep_days` and `keep_runs` would delete; what `max_mb` takes is only known afterwards). Only completed and rejected runs are deleted, together with their worktree and
branch; anything that can still be continued stays. Results of deleted runs no longer count
when choosing agents, so prefer `keep_output_days`. Only your global configuration can set
this, not a repository's.

## Limits and permissions

```toml
[limits]
agent_timeout_secs = 1800
test_timeout_secs = 900
max_agents_per_step = 3

# Per run. No new agent session starts once one of these is reached.
max_cost_usd = 5.0         # known cost, charged and estimated together
max_sessions = 8           # agent sessions; also limits subscriptions
max_agent_minutes = 60
max_input_tokens = 2_000_000
max_output_tokens = 200_000
warn_at = 0.8              # share of a limit from which to warn and not to escalate

# Everything on this machine together. Others wait, first come, first served.
max_concurrent_runs = 4
max_runs_per_repo = 2      # no limit unless set
max_queued_runs = 50       # more are refused
max_concurrent_agents = 4
max_concurrent_checks = 2

[permissions]
shell = "allowlist"    # or "deny", or "allow": anything not explicitly denied
network = false
allow_commands = ["cargo test", "npm test"]   # replaces the default list
deny_commands = ["npm run deploy"]            # added to the built-in denials
```

The commands of `[verify]` are allowed as well, unless they are a single word.

A cost or token limit can only count what agents report. Subscription use and unpriced
models cost nothing here, so limit those by sessions or time. An agent can also have limits
of its own, for example to leave some of a subscription's allowance for yourself:

```toml
[agents.codex]
max_sessions_per_day = 20  # in the last 24 hours; other agents take over after that
max_concurrent = 1
```

`max_concurrent` works for `[providers.<name>]` too. These are your limits: how much of an
allowance the provider has left cannot be seen from here.

If no agent can plan a task, it continues without a plan and says so. A high-risk task, or a
profile with `plan_approval = "always"`, stops for you instead.
