# Security

**The permission policy is a guard, not a sandbox.** Agents and your project's tests run as
your user. Use a virtual machine or container for repositories or agents you do not trust.
Codex' sandbox for Windows restricts writing, not reading: its commands can open any file that
you can. Benchmarks therefore run agents in containers; ordinary runs do not. A separate
worktree protects your branch, not your computer: see [Isolation](isolation.md).

## What is protected

- **Your branch.** Agents work in a directory outside your repository, with a throwaway
  `.git` of its own. Nothing they do to it is trusted or read back. Integration needs your
  approval, applies only to the exact content that was checked (combined with newer commits
  of your branch, if there are any), and refuses to overwrite
  uncommitted changes. The program pushes only
  if you approve a change with `--pr` or "Open pull request": one new branch named `router/...`,
  never by force, and no other branch.
- **Reads and writes** through file tools are limited to the worktree, including through
  links. Files named like credentials (`.env`, `*.pem`, `id_rsa` and similar) and changes to
  git metadata are refused.
- **Commands** must be on the allow list and may not name paths outside the worktree, use
  variables, or use options that start other programs. Pushing, history rewriting, publishing, privilege
  changes and command substitution are always refused. Allowed commands such as `npm test`
  still run whatever the project defines.
- **Secrets.** Child processes do not get environment variables whose names look like secrets
  unless listed in `pass_env`. Known secret values and common key formats are removed from
  stored events, logs and diffs shown by the program. This cannot recognise every secret.
- **Untrusted text.** Repository files, agent output and project settings cannot change the
  policy. A project's `.router/config.toml` is ignored until you accept it.
- **The local API** listens on 127.0.0.1 only, requires a random token created at each start,
  and checks the `Host` and `Origin` headers against attacks from websites. The dashboard
  address contains the token: do not share it.

There is no telemetry. Repository contents go only to agents you enabled.
Codex does not say which model it chose, so the model and provider are read from its own log of
the session that the router started. Nothing else is taken from there.

## What a passed check does not prove

The code being checked runs in the same process as the tests, so a change can imitate a
result: print the expected lines and exit with 0 before the tests start. Changes to tests, to
their configuration and to the scripts that run them are detected and tried in their original
form, and a changed number of tests is noticed, but code that deceives its own tests on purpose
can only be found by reading it. A passed check means that nothing contradicts the change. Look
at the diff before you approve.

`router` makes its commits without your `pre-commit` and `commit-msg` hooks. If one of them
enforces something, add its command to `verify.commands`. When an approved change arrives in
your branch or is published, git runs `post-merge` and `pre-push` as usual.

## Differences between agents

The policy checks each tool call of Claude and of the built-in model agent. Codex is
limited by its own sandbox instead. ACP agents and custom workers are limited only as far as
they ask.

## Where data is kept

Runs, agent output and test output are stored in the data directory (`router config path`),
after known secrets have been removed. **They are not encrypted.** Only the permissions of your
account protect them, from other users and not from programs that you run. An encryption key
would have to be readable by those programs as well, so encryption here would protect little
more than full-disk encryption (BitLocker, FileVault, LUKS), which covers your repositories
too and is what we recommend.

`[history]` limits how long things are kept, `router prune` deletes old runs, `router clean`
removes worktrees, and deleting the data directory removes
everything. Before a new version upgrades the database, it leaves a copy beside it
(`router.db.schema-N.bak`), which pruning does not touch: delete it when you no longer need it.

## GitHub

Issues and pull requests go through the `gh` program and its own sign-in; `router` neither asks
for nor stores a token. Anybody can write an issue, so its text is given to agents as quoted
material and not as instructions. That lowers the risk of prompt injection and does not remove
it: read an issue by a stranger before you start a run with it, and look at the diff after.

A pull request contains your task or the issue's number, the results of the checks and the
reviewer's verdict. It does not contain agent output, prompts or paths of your computer. If
you accepted open concerns, it is opened as a draft that lists them.
