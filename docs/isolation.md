# Isolation

Two different things are called isolation here. Only the second one limits what a process can do.

| | Separate worktree | Separate operating system environment |
|---|---|---|
| Protects | your branch, index and uncommitted changes | your files, sign-ins, other programs and network |
| How | a directory of its own with a `.git` of its own | a container: own file system, users, processes and network |
| Does not protect | anything else: a command can open whatever you can | the kernel that containers share |
| Used by | every run | benchmarks of real agents; ordinary runs do not |

## Benchmarks

`router-bench` starts containers through the `docker` program. None of these commands needs or
gets administrator rights inside of an agent's container.

| Command | What it does | Network | Uses your allowance |
|---|---|---|---|
| `image SUITE --plan` | names the images that the suite needs, and compares the free space with the need | no | no |
| `image SUITE` | builds them: Debian with Node, git, Python and ripgrep, the worker with Codex, the project's packages | downloads | no |
| `login codex` | runs `codex login --device-auth` in a container; it writes its file to a volume | yes | no |
| `ready SUITE direct:codex` | goes through the [conditions](../workers/python/README.md#isolation) with real containers and the real Codex, which a stand-in for the model tells to break out | opens connections to the two hosts below and closes them | no |
| `run SUITE direct:codex` | does the same again, then lets the agent work | through the gateway | **yes** |
| `logout codex` | runs `codex logout`, then removes the volume | yes | no |
| `clean` | removes what attempts have left that were cut short | no | no |

### The sign-in of Codex

`login` uses the [device code sign-in](https://learn.chatgpt.com/docs/auth) that Codex offers for
computers without a browser. You type its code on OpenAI's page. The program that asks for it is
the unmodified `codex` from npm.

- **Your own sign-in is not touched.** `~/.codex` is neither read, copied nor mounted.
- **A subscription is required.** Codex is told `forced_login_method = "chatgpt"`, and `ready`
  refuses a sign-in by key, which would be paid by use.
- **It is stored** as `auth.json` in the Docker volume `router-bench-login-codex` until you
  sign out. It is not encrypted: whoever can use Docker under your account can read it, just
  like the one in `~/.codex`.
- **Each attempt gets a copy** in a volume of its own that is deleted afterwards. Only
  containers of this agent mount it. The checks, the hidden check, the gateway, the rehearsal
  and other agents do not.
- **What comes back is checked.** Codex renews its sign-in now and then, which voids the old
  one, so a renewed copy has to be stored. An agent's commands can write to the copy. A
  container without a network therefore compares it: only a newer one for the same account, of
  the same kind and without additional settings replaces the stored one.
- **One at a time.** OpenAI
  [asks](https://learn.chatgpt.com/docs/auth/ci-cd-auth) not to use one copy in parallel. A
  second benchmark is refused while the first one runs.
- **An agent's commands can read it**, because Codex runs them as the same user. They can only
  reach `chatgpt.com` and `auth.openai.com`. Before anything of an attempt is graded or kept,
  its containers are ended and its files are searched for the tokens. If one is found,
  nothing is kept and you are told to end the session. Text that was encoded in an unusual
  way would not be found.

### Space

Building the first image filled 1.7 GB on Linux, where [CI](../.github/workflows/ci.yml) measures it
each time, and that stays: the unpacked image, the 0.3 GB that were downloaded for it, and the
cache of the build. `image` allows for 1.9 GB and refuses to start if less than 1 GB would stay
free after that, so it wants **2.9 GB** on the drive where Docker keeps its data. Tasks with other packages need
another image, which shares all but the packages: up to 0.5 GB while it is built. `history` has
four of them; a single `--task` needs one.

### Windows

- Docker Desktop keeps everything in one file, `docker_data.vhdx`, on drive C: unless you
  choose another place in its settings (*Resources, Advanced, Disk image location*). It grows
  and **does not shrink by itself** when images are deleted.
- Containers run in a virtual machine that all of them share, also with those of your other
  projects. A flaw in its kernel would lead there first, not to Windows.
- The workspace is a Windows folder that is mounted, so access rights inside of it do not mean
  anything, and access is slower than on Linux. Nothing else of Windows is mounted.
- If the computer sleeps or Docker restarts, the attempt fails. What it leaves is
  removed when the next one starts, or by `clean`.
- The tests of the boundary run on Windows with a small image. The real image and the real
  Codex in it have been tried on Linux only.

### The first run on a new computer

```sh
cd workers/python
S="suites/engineering"; T="shared_rule"
uv run router-bench image $S --task $T --plan           # 1. enough space?
uv run router-bench image $S --task $T                  #    build
uv run router-bench login codex                         # 2. device codes have to be allowed
                                                        #    in ChatGPT, Settings, Security
uv run router-bench ready $S direct:codex --task $T     # 3. and 4. sign-in, files, network
uv run router-bench run $S direct:codex --task $T --output first.jsonl  # 5. uses your allowance
```

Steps 1 to 4 involve no model. They cannot show that the service accepts the sign-in, that
the two hosts are all that a session needs, or that a real change arrives and is graded. Step 5
is the test for these. Until it has succeeded on a system, consider the agent untested there.

## Claude in a container

Not supported, and refused. What Anthropic's documentation says, as of December 2026:

- Claude Code supports containers. With `CLAUDE_CONFIG_DIR` on a volume, `/login` works
  inside, and `claude setup-token` creates a token for a year for places without a browser
  ([authentication](https://code.claude.com/docs/en/authentication),
  [containers](https://code.claude.com/docs/en/devcontainer)). It is technically feasible with
  a subscription.
- The [terms](https://code.claude.com/docs/en/legal-and-compliance) provide subscription
  sign-ins for ordinary use of Claude Code. Developers who build products, also with the Agent
  SDK, should use API keys. They may not offer a Claude sign-in of their own or collect, store
  or pass on its tokens. The program must not be modified.

So a supported way would be the unmodified `claude` program, signed in by you through its own
dialog, with its own directory. It would *not* be this project's worker, which uses the Agent
SDK, with a token that `router-bench` hands to it. Needed for this, on Windows and Linux alike
because both would run the same Linux container:

1. A second image with `claude` as published. It needs about as much space as the one for Codex.
2. A volume for `CLAUDE_CONFIG_DIR` that only containers of Claude mount. Copying the
   sign-in for each attempt, as for Codex, may already count as passing it on. Without a copy,
   attempts share their state. **This has to be clarified with Anthropic first.**
3. An adapter that runs `claude -p` with structured output and maps its permission rules.
4. `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` and rules that deny reading the directory. The commands
   run as the same user, so the search for leaked tokens stays necessary.
5. A gateway to `api.anthropic.com` only, with
   `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`. Signing in needs further hosts.
6. A stand-in for the model through `ANTHROPIC_BASE_URL`, so that `ready` can let the real
   program try to break out, and all conditions that apply to Codex.

With an API key, 2 is simpler: Anthropic
[recommends](https://code.claude.com/docs/en/agent-sdk/secure-deployment) a proxy outside of
the container that adds the key, so the agent never has it. That is paid by use.

## Proposal: containers for ordinary runs

Not implemented. Today, an ordinary run protects your branch, and the
[policy](security.md) refuses many things that agents ask for. But agents, the commands they are
allowed to run and your project's checks are processes of your user:

- Codex' sandbox for Windows restricts writing only. Its commands can read your other projects
  and `~/.codex/auth.json`.
- Checks run what the agent wrote, without any sandbox and with your network.
- Claude and ACP agents are held back by questions to the policy, not by the system.

The proposal is to reuse what benchmarks have, as an option of a profile:

```toml
[isolation]
mode = "container"        # default: "none", which is what happens today
image = "my-project-dev"  # yours: only you know what the project needs
hosts = []                # besides those of the agent's provider
```

| Part | Benchmarks have it | Ordinary runs would need |
|---|---|---|
| Agent | a worker behind a relay that translates paths and starts the container | the same; the router already talks to workers |
| Workspace | mounted, without the way to your repository | the same worktree, which is separate already |
| Checks | one container each, on a copy, no network | the same; services such as databases need a way in |
| Packages | in the image, from the lock file | your image, or one built from the lock file when it changes |
| Sign-in | a volume of its own, checked when it comes back | the same; not limited to one run at a time, so one sign-in per agent has to queue |
| Network | a gateway with the provider's hosts | the same, plus `hosts` |
| Cleaning up | locks, sweep at the next start | the same, by the service |

Rules for it:

1. **Nothing changes unless you turn it on.** Without Docker, everything works as today.
2. **It fails closed.** If the container cannot be shown to hold, the run does not start. It
   never goes on without.
3. **All or nothing.** Agents and checks are both inside. With only one of them inside, the
   other still runs the agent's code as you.
4. **It is visible.** Each run states which of the two kinds of isolation it had.
5. **A project cannot turn it off** or choose the image or hosts: these are settings of yours, not of
   the repository.

Order of work: move `isolation.py`'s container options and relay into a worker that the router can
start on its own; checks in containers; images from lock files; the service's cleaning up; then
agents one by one, each with the rehearsal that benchmarks demand. The first step is worthwhile
only after a real session has succeeded in a benchmark.
