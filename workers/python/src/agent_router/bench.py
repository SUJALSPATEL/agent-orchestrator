"""Compares agents or profiles on tasks with a known way to check the result.

Every attempt gets a fresh repository and its own data directory. Grading files
are only added after the agent has finished, so it cannot fit its work to them.
A task can also be a commit of a real project: agents start from the state
before it, without the history that contains the solution, and the tests of that
commit grade their work. Real agents cost money or subscription usage.

The question is what a *correct* result costs. Failed attempts are therefore part
of the price of the successful ones.
"""

import argparse
import hashlib
import io
import json
import math
import os
import platform
import re
import shutil
import stat
import statistics
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import uuid
from collections import defaultdict
from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, suppress
from datetime import UTC, datetime
from pathlib import Path
from typing import Literal

from pydantic import BaseModel, ConfigDict, Field, ValidationError


class Source(BaseModel):
    """A commit that solved the task."""

    model_config = ConfigDict(extra="forbid")

    repository: str
    """Directory of a clone below the one given with `--sources`."""
    commit: str = Field(pattern=r"^[0-9a-f]{40}$")
    tests: list[str] = Field(min_length=1)
    """Files of the commit that grade the work."""
    dependencies: list[str] = []
    """Installed packages that are copied from the clone, such as `node_modules`."""


class Task(BaseModel):
    model_config = ConfigDict(extra="forbid")

    name: str
    prompt: str
    category: str = ""
    source: Source | None = None
    """Without it, `repo`, `grading` and `solution` are directories of the suite."""
    check: list[str] = Field(min_length=1)
    """Decides in the end; the agents never learn about it."""
    visible: list[list[str]] = []
    """Checks of the project itself, which the router runs. Empty: whatever it detects."""


class Suite(BaseModel):
    model_config = ConfigDict(extra="forbid")

    description: str = ""
    visible: list[list[str]] = []
    """For tasks that do not state their own."""
    tasks: list[Task] = Field(min_length=1)

    @classmethod
    def read(cls, folder: Path) -> "Suite":
        suite = cls.model_validate(tomllib.loads((folder / "suite.toml").read_text("utf-8")))
        for task in suite.tasks:
            task.visible = task.visible or suite.visible
        return suite


class Attempt(BaseModel):
    task: str
    variant: str
    passed: bool
    state: str
    seconds: float
    reported_usd: float
    estimated_usd: float
    unpriced_steps: int
    sessions: int = 0
    input_tokens: int = 0
    output_tokens: int = 0
    verification: str = "none"
    """What the router concluded from the checks it could see."""
    integrated: bool = False
    """The router had no concern left that a person would have to decide on."""
    regressions: int = 0
    repairs: int = 0
    findings: int = 0
    category: str = ""
    models: list[str] = []
    quota: dict[str, float] = {}
    """Percent of each subscription window used up meanwhile, by whomever."""
    note: str = ""

    @property
    def usd(self) -> float:
        return self.reported_usd + self.estimated_usd

    @property
    def ran(self) -> bool:
        """Otherwise this says something about the setup and nothing about the agents."""
        return self.sessions > 0 or self.state == "timed out"

    @property
    def misjudged(self) -> bool:
        """The router vouched for a result that is wrong."""
        return self.verification in ("passed", "fixed") and not self.passed


class Conditions(BaseModel):
    """What has to be the same for results to be comparable."""

    kind: Literal["conditions"] = "conditions"
    suite: str
    suite_hash: str
    router: str
    platform: str
    started: str


class Variant(BaseModel):
    """What is compared, written as `profile:economy`, `agent:codex` or `direct:codex`.

    `agent` uses one agent for every role of the default profile. `direct` is the
    baseline an orchestrator has to beat: the agent gets the task once, without
    plan, review or repairs. `replay` costs nothing: it puts the `solution` or
    `nothing` in place, to find out whether the suite works.
    """

    kind: str
    name: str

    @classmethod
    def parse(cls, text: str) -> "Variant":
        kind, _, name = text.partition(":")
        if kind not in ("agent", "profile", "direct", "replay") or not name:
            raise argparse.ArgumentTypeError("expected profile:NAME, agent:NAME or direct:NAME")
        if kind == "replay" and name not in ("solution", "nothing"):
            raise argparse.ArgumentTypeError("expected replay:solution or replay:nothing")
        return cls(kind=kind, name=name)

    def __str__(self) -> str:
        return f"{self.kind}:{self.name}"


def command(args: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: float = 120):
    return subprocess.run(
        args,
        cwd=cwd,
        env=env,
        timeout=timeout,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        encoding="utf-8",
        errors="replace",
    )


def git(clone: Path, *args: str) -> bytes:
    done = subprocess.run(
        # Files as they were committed, whatever this system prefers.
        ["git", "-c", "core.autocrlf=false", *args],
        cwd=clone, stdin=subprocess.DEVNULL, capture_output=True, timeout=300,
    )  # fmt: skip
    if done.returncode != 0:
        problem = done.stderr.decode(errors="replace").strip()
        raise RuntimeError(f"git {args[0]} failed in {clone}: {problem}")
    return done.stdout


class Material:
    """The files of a task: where it starts, what grades it and what solves it."""

    def __init__(self, task: Task, suite: Path, sources: Path | None):
        self.source = task.source
        self.folder = suite / task.name
        if self.source:
            if sources is None:
                raise RuntimeError(f"{task.name} needs --sources, the directory of your clones")
            self.clone = sources / self.source.repository

    def _extract(self, revision: str, target: Path, paths: list[str] | None = None) -> None:
        archive = git(self.clone, "archive", "--format=tar", revision, "--", *(paths or ["."]))
        with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
            tar.extractall(target, filter="data")

    def start(self, target: Path) -> None:
        if self.source:
            target.mkdir(parents=True)
            self._extract(f"{self.source.commit}^", target)
        else:
            shutil.copytree(self.folder / "repo", target)

    def grade(self, target: Path) -> None:
        """Adds what the check needs."""
        if self.source:
            self._extract(self.source.commit, target, self.source.tests)
        else:
            shutil.copytree(self.folder / "grading", target, dirs_exist_ok=True)
        for origin, name in self.dependencies():
            if not (target / name).exists():
                shutil.copytree(origin, target / name)

    def solve(self, target: Path) -> None:
        """Only for `check` and `replay`: agents never get to see it."""
        if self.source:
            names = ["diff", "--name-only", "-z", "--no-renames", "--diff-filter=AM"]
            commit = self.source.commit
            changed = git(self.clone, *names, f"{commit}^", commit).decode().split("\0")
            target.mkdir(parents=True, exist_ok=True)
            self._extract(commit, target, [path for path in changed if path])
        else:
            shutil.copytree(self.folder / "solution", target, dirs_exist_ok=True)

    def dependencies(self) -> list[tuple[Path, str]]:
        found = []
        for name in self.source.dependencies if self.source else []:
            origin = self.clone / name
            if not origin.is_dir():
                raise RuntimeError(f"install the packages of {self.clone} first: no {name}")
            found.append((origin, name))
        return found


def create_repository(material: Material, target: Path) -> None:
    material.start(target)
    identity = ["-c", "user.name=bench", "-c", "user.email=bench@localhost"]
    for args in (["init", "-q"], ["add", "."], [*identity, "commit", "-qm", "Start"]):
        done = command(["git", *args], target)
        if done.returncode != 0:
            raise RuntimeError(f"git {args[0]} failed: {done.stderr.strip()}")


@contextmanager
def scratch_directory() -> Iterator[Path]:
    """Like `TemporaryDirectory`, but with ordinary inherited permissions.

    On Windows Python restricts temporary directories to the owner of each file.
    Codex runs commands as a separate user there, so files it creates would not
    be readable by anyone else.
    """
    path = Path(tempfile.gettempdir()) / f"router-bench-{uuid.uuid4().hex[:12]}"
    path.mkdir()
    try:
        yield path
    finally:
        # Windows may still hold a file of a just finished agent.
        shutil.rmtree(path, onexc=_make_writable_and_retry)


def _make_writable_and_retry(remove: Callable[[str], object], path: str, _: Exception) -> None:
    # Git marks its objects read-only, which Windows refuses to delete.
    with suppress(OSError):
        os.chmod(path, stat.S_IWRITE)
        remove(path)


DIRECT = """
[profiles.bench-direct]
description = "One agent, one attempt"
explore = "never"
plan = "never"
review = "never"
max_repairs = 0
max_review_repairs = 0
"""


def configuration_file(router: str, env: dict[str, str]) -> Path:
    """`env` names a temporary data directory: every command of the router opens,
    and if necessary upgrades, its database, which must not be the user's."""
    shown = command([router, "config", "path"], Path.cwd(), env).stdout
    prefix = "Configuration: "
    for line in shown.splitlines():
        if line.startswith(prefix):
            return Path(line.removeprefix(prefix).strip())
    raise RuntimeError("the router did not say where its configuration is")


def with_python(args: list[str]) -> list[str]:
    return [sys.executable if part == "{python}" else part for part in args]


COPY = "import shutil, sys; shutil.copytree(sys.argv[1], sys.argv[2], dirs_exist_ok=True)"


def prepare(
    router: str, task: Task, variant: Variant, temp: Path, material: Material
) -> tuple[list[str], dict]:
    """Options and environment for the variant. The user's configuration stays as it is."""
    env = {**os.environ, "ROUTER_DATA_DIR": str(temp / "data")}
    replay = variant.kind == "replay"
    direct = variant.kind == "direct" or replay
    if direct or task.visible:
        own = configuration_file(router, env)
        # A replay must not be able to reach agents that cost something.
        text = own.read_text("utf-8") if own.is_file() and not replay else ""
        if task.visible:
            text = re.sub(r"(?ms)^\[verify\].*?(?=^\[|\Z)", "", text)
            # JSON's notation for lists of strings is also TOML's.
            commands = json.dumps([with_python(args) for args in task.visible])
            text += f"\n[verify]\ncommands = {commands}\n"
            if copies := material.dependencies():
                setup = [[sys.executable, "-c", COPY, str(a), b] for a, b in copies]
                text += f"setup = {json.dumps(setup)}\n"
        if replay:
            files = temp / "replay"
            files.mkdir()
            if variant.name == "solution":
                material.solve(files)
            place = json.dumps(str(files))
            text += (
                '\n[agents.replay]\nenabled = true\nadapter = "worker"\n'
                f"command = {json.dumps(sys.executable)}\n"
                'args = ["-m", "agent_router.replay"]\ncost_tier = "free"\n'
                f'options = {{ capabilities = ["file_editing"], files = {place} }}\n'
            )
        (temp / "config").mkdir()
        (temp / "config" / "config.toml").write_text(text + (DIRECT if direct else ""), "utf-8")
        env["ROUTER_CONFIG_DIR"] = str(temp / "config")
    if direct:
        agent = "replay" if replay else variant.name
        return ["--profile", "bench-direct", "--agent", agent], env
    return [f"--{variant.kind}", variant.name], env


def last_line(output: str) -> dict:
    lines = output.splitlines()
    return json.loads(lines[-1]) if lines else {}


def ask(router: str, args: list[str], repo: Path, env: dict[str, str]) -> dict:
    """Answers of the router that only describe; without one, nothing is known."""
    with suppress(subprocess.TimeoutExpired, json.JSONDecodeError):
        return json.loads(command([router, "--json", *args], repo, env).stdout)
    return {}


Windows = dict[str, tuple[float, str]]


def quota(router: str, repo: Path, env: dict[str, str]) -> Windows:
    """Use of each subscription window in percent, and when it starts anew."""
    known = ask(router, ["quota"], repo, env).get("windows", [])
    return {
        f"{w['account']} {w['window']}": (w["used_percent"], w.get("resets_at") or "")
        for w in known
        if w.get("used_percent") is not None
    }


def used(before: Windows, after: Windows) -> dict[str, float]:
    # A window that started anew in between says nothing.
    minutes = 16
    return {
        name: round(percent - before[name][0], 2)
        for name, (percent, resets) in after.items()
        if name in before
        and before[name][1][:minutes] == resets[:minutes]
        and percent >= before[name][0]
    }


def note_work(result: Attempt, router: str, repo: Path, env: dict[str, str]) -> None:
    """What the agents used. Also known if the attempt was cut short."""
    for row in ask(router, ["stats"], repo, env).get("by_provider", []):
        result.reported_usd += row["reported_usd"]
        result.estimated_usd += row["estimated_usd"]
        result.unpriced_steps += row["unpriced_steps"]
        result.sessions += row["steps"]
        result.input_tokens += row["input_tokens"]
        result.output_tokens += row["output_tokens"]


def note_run(result: Attempt, run: dict, router: str, repo: Path, env: dict[str, str]) -> None:
    result.state = run["state"]
    verification = run.get("verification") or {}
    result.verification = verification.get("status", "none")
    result.regressions = len(verification.get("regressions") or [])
    result.findings = len((run.get("review") or {}).get("findings") or [])
    steps = ask(router, ["inspect", run["id"]], repo, env).get("steps", []) if "id" in run else []
    result.repairs = sum(step.get("role") == "debugger" for step in steps)
    result.models = sorted({
        " ".join(filter(None, (step["agent"], step.get("agent_version"), step.get("model"))))
        for step in steps
    })  # fmt: skip


def attempt(
    router: str, suite: Path, task: Task, variant: Variant, timeout: float,
    sources: Path | None = None, windows: Windows | None = None,
) -> Attempt:  # fmt: skip
    """`windows` carries what is known about subscriptions from one attempt to the next."""
    windows = {} if windows is None else windows
    with scratch_directory() as temp:
        repo = temp / "repo"
        material = Material(task, suite, sources)
        create_repository(material, repo)
        options, env = prepare(router, task, variant, temp, material)
        result = Attempt(
            task=task.name, variant=str(variant), passed=False, state="unknown", seconds=0,
            reported_usd=0, estimated_usd=0, unpriced_steps=0, category=task.category,
        )  # fmt: skip
        paid = variant.kind != "replay"
        if paid:
            windows.update(quota(router, repo, env))
        started = time.monotonic()

        def step(*args: str) -> subprocess.CompletedProcess[str]:
            left = max(1.0, timeout - (time.monotonic() - started))
            return command([router, "--json", *args], repo, env, left)

        run: dict = {}
        try:
            done = step("run", task.prompt, *options)
            run = last_line(done.stdout)
            # The plan is the agents' work; a person would normally let it pass.
            while run.get("state") == "awaiting_plan_approval":
                done = step("approve", run["id"])
                run = last_line(done.stdout)
        except subprocess.TimeoutExpired:
            result.state = "timed out"
        result.seconds = time.monotonic() - started
        note_work(result, router, repo, env)
        if paid:
            after = quota(router, repo, env)
            result.quota = used(windows, after)
            windows.update(after)
        if result.state == "timed out":
            return result
        if "state" not in run:
            result.state, result.note = "not started", done.stderr.strip()[-300:]
            return result
        note_run(result, run, router, repo, env)
        workspace = run.get("workspace")
        if run["state"] != "awaiting_final_approval" or not workspace:
            result.note = run.get("error") or ""
            return result
        graded = Path(workspace["worktree"])
        # Whoever only trusts the router would accept whatever it has no doubts about.
        if "id" in run:
            approval = command([router, "approve", run["id"]], repo, env, 600)
            if approval.returncode == 0:
                result.integrated, graded = True, repo
            else:
                result.note = f"held back: {(approval.stdout + approval.stderr).strip()[:600]}"
        material.grade(graded)
        try:
            check = command(with_python(task.check), graded, timeout=600)
        except subprocess.TimeoutExpired:
            result.note += "\nthe check timed out"
            return result
        result.passed = check.returncode == 0
        if not result.passed:
            result.note += "\n" + (check.stdout + check.stderr).strip()[-300:]
        return result


def examine(task: Task, suite: Path, sources: Path | None) -> str:
    """Why the task cannot tell right from wrong, or nothing if it can."""
    # Files of the same size and second would be taken for the compiled ones.
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    material = Material(task, suite, sources)
    with scratch_directory() as temp:
        material.start(temp / "repo")
        material.grade(temp / "repo")
        check = with_python(task.check)
        before = command(check, temp / "repo", env, 600)
        if before.returncode == 0:
            return "its check passes before anybody has worked on it"
        material.solve(temp / "repo")
        after = command(check, temp / "repo", env, 600)
        if after.returncode != 0:
            return f"the solution fails: {(after.stdout + after.stderr).strip()[-1500:]}"
    return ""


def interval(passed: int, total: int) -> tuple[float, float]:
    """95% Wilson score interval: the success rates these results are compatible with."""
    if total == 0:
        return 0.0, 1.0
    z, rate = 1.96, passed / total
    center = rate + z * z / (2 * total)
    spread = z * math.sqrt(rate * (1 - rate) / total + z * z / (4 * total * total))
    scale = 1 + z * z / total
    return max(0.0, (center - spread) / scale), min(1.0, (center + spread) / scale)


def details(groups: dict[str, list[Attempt]]) -> list[str]:
    lines = []
    tasks = list(dict.fromkeys(a.task for group in groups.values() for a in group))
    if len(tasks) > 1:
        lines += ["", f"| Task | {' | '.join(groups)} |", "|---|" + "---|" * len(groups)]
        for task in tasks:
            chosen = [[a.passed for a in group if a.task == task] for group in groups.values()]
            cells = [f"{sum(c)}/{len(c)}" if c else "" for c in chosen]
            lines.append(f"| {task} | {' | '.join(cells)} |")
    for variant, group in groups.items():
        windows: dict[str, float] = defaultdict(float)
        for a in group:
            for name, percent in a.quota.items():
                windows[name] += percent
        if windows:
            spent = ", ".join(f"{percent:g}% of {name}" for name, percent in windows.items())
            lines += ["", f"Subscriptions during {variant}: {spent}."]
        if models := sorted({model for a in group for model in a.models}):
            lines += ["", f"Took part in {variant}: {', '.join(models)}."]
    return lines


def summary(attempts: list[Attempt]) -> str:
    groups: dict[str, list[Attempt]] = defaultdict(list)
    idle: dict[str, int] = defaultdict(int)
    for a in attempts:
        if a.ran:
            groups[a.variant].append(a)
        else:
            idle[a.variant] += 1
    lines = [
        "| Variant | Correct | Plausible rate | Cost per correct result | Sessions per correct "
        "| Tokens per correct | Median time | Wrong but vouched for | Correct without help "
        "| Repairs | Regressions |",
        "|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    ranges = {}
    for variant, group in groups.items():
        passed = sum(a.passed for a in group)
        low, high = ranges[variant] = interval(passed, len(group))

        def per_success(total: float, text: str, passed: int = passed) -> str:
            return text.format(total / passed) if passed else "no correct result"

        cost = per_success(sum(a.usd for a in group), "${:.4f}")
        if unpriced := sum(a.unpriced_steps for a in group):
            known = "more than " if passed and any(a.usd for a in group) else ""
            cost = f"{known}{cost if known else 'unknown'} ({unpriced} steps without a price)"
        tokens = sum(a.input_tokens + a.output_tokens for a in group)
        lines.append(
            f"| {variant} | {passed}/{len(group)} | {low:.0%} to {high:.0%} | {cost} "
            f"| {per_success(sum(a.sessions for a in group), '{:.1f}')} "
            f"| {per_success(tokens, '{:,.0f}') if tokens else 'not reported'} "
            f"| {statistics.median(a.seconds for a in group):.0f} s "
            f"| {sum(a.misjudged for a in group)} "
            f"| {sum(a.passed and a.integrated for a in group)}/{len(group)} "
            f"| {sum(a.repairs for a in group)} | {sum(a.regressions for a in group)} |"
        )
    lines += details(groups)
    for variant, count in idle.items():
        lines += ["", f"Not counted: {count} attempts of {variant} in which no agent ever started."]
    if len(ranges) > 1:
        best_low = max(low for low, _ in ranges.values())
        worst_high = min(high for _, high in ranges.values())
        if worst_high < best_low:
            lines += ["", "The success rates differ by more than chance explains."]
        else:
            lines += [
                "",
                "These results do not show that any variant succeeds more often than another. "
                "A lower cost says little without many more attempts.",
            ]
    return "\n".join(lines)


def suite_hash(folder: Path) -> str:
    digest = hashlib.sha256()
    for file in sorted(folder.rglob("*")):
        if file.is_file() and "__pycache__" not in file.parts:
            content = file.read_bytes().replace(b"\r\n", b"\n")
            digest.update(f"{file.relative_to(folder).as_posix()}\0{len(content)}\0".encode())
            digest.update(content)
    return digest.hexdigest()[:16]


def report(files: list[Path]) -> str:
    """Summarizes saved results, provided that they can be compared."""
    conditions, attempts = [], []
    for file in files:
        for line in file.read_text("utf-8").splitlines():
            if json.loads(line).get("kind") == "conditions":
                conditions.append(Conditions.model_validate_json(line))
            else:
                attempts.append(Attempt.model_validate_json(line))
    same = {(c.suite, c.suite_hash, c.router, c.platform) for c in conditions}
    if len(same) > 1:
        listed = "\n".join(f"- {', '.join(c)}" for c in sorted(same))
        raise ValueError(f"the results were obtained under different conditions:\n{listed}")
    if not attempts:
        raise ValueError("there are no results")
    header = "".join(f"Suite {c[0]} ({c[1]}), {c[2]}, {c[3]}\n\n" for c in same)
    return header + summary(attempts)


def main() -> None:
    parser = argparse.ArgumentParser(prog="router-bench", description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    shown = commands.add_parser("report", help="summarize results saved with --output")
    shown.add_argument("files", type=Path, nargs="+")
    run = commands.add_parser("run", help="let agents work on a suite; this costs usage")
    run.add_argument("suite", type=Path, help="directory containing suite.toml")
    run.add_argument("variants", nargs="+", type=Variant.parse,
                     metavar="profile:X|agent:X|direct:X|replay:X")  # fmt: skip
    run.add_argument("--repeat", type=int, default=1, help="attempts per task and variant")
    run.add_argument("--timeout", type=float, default=1800, help="seconds per attempt")
    run.add_argument("--router", default="router", help="path of the router program")
    run.add_argument("--output", type=Path, help="also append every attempt as JSON lines")
    checked = commands.add_parser("check", help="test the tasks of a suite; this is free")
    checked.add_argument("suite", type=Path, help="directory containing suite.toml")
    checked.add_argument("--jobs", type=int, default=2, help="tasks to check at once")
    for command_parser in (run, checked):
        command_parser.add_argument("--task", action="append", help="only this task; repeatable")
        command_parser.add_argument("--sources", type=Path, help="directory of your clones")
    args = parser.parse_args()
    if args.action == "report":
        try:
            print(report(args.files))
        except (OSError, ValueError) as e:
            parser.error(str(e))
        return
    try:
        suite = Suite.read(args.suite)
    except (OSError, tomllib.TOMLDecodeError, ValidationError) as e:
        parser.error(f"cannot use this suite: {e}")
    if args.task:
        suite.tasks = [task for task in suite.tasks if task.name in args.task]
        if len(suite.tasks) != len(set(args.task)):
            parser.error("the suite does not have all of these tasks")
    folder, sources = args.suite.resolve(), args.sources and args.sources.resolve()
    if args.action == "check":
        with ThreadPoolExecutor(args.jobs) as pool:
            problems = list(pool.map(lambda task: examine(task, folder, sources), suite.tasks))
        for task, problem in zip(suite.tasks, problems, strict=True):
            print(f"{task.name}: {problem or 'ok'}")
        sys.exit(1 if any(problems) else 0)
    router = shutil.which(args.router)
    if router is None:
        parser.error(f"{args.router} was not found")
    router = str(Path(router).resolve())

    def save(record: BaseModel) -> None:
        if args.output:
            with args.output.open("a", encoding="utf-8") as file:
                file.write(record.model_dump_json() + "\n")

    save(Conditions(
        suite=args.suite.resolve().name, suite_hash=suite_hash(args.suite),
        router=command([router, "--version"], Path.cwd()).stdout.strip(),
        platform=platform.system(), started=datetime.now(UTC).isoformat(timespec="seconds"),
    ))  # fmt: skip
    attempts = []
    windows: Windows = {}
    # Variants take turns, so that a slow hour of a provider affects all.
    for _ in range(args.repeat):
        for task in suite.tasks:
            for variant in args.variants:
                result = attempt(router, folder, task, variant, args.timeout, sources, windows)
                attempts.append(result)
                failure = "WRONG" if result.ran else "NOT RUN"
                mark = f"{'correct' if result.passed else failure} ({result.state}) {result.note}"
                print(f"{variant} {task.name}: {mark} [{result.seconds:.0f} s]", file=sys.stderr)
                save(result)
    print(summary(attempts))


if __name__ == "__main__":
    main()
