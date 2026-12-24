"""Compares agents or profiles on tasks with a known way to check the result.

Every attempt gets a fresh repository and its own data directory. Grading files
are only added after the agent has finished, so it cannot fit its work to them.
Real agents cost money or subscription usage.

The question is what a *correct* result costs. Failed attempts are therefore part
of the price of the successful ones.
"""

import argparse
import hashlib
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
import tempfile
import time
import tomllib
import uuid
from collections import defaultdict
from collections.abc import Callable, Iterator
from contextlib import contextmanager, suppress
from datetime import UTC, datetime
from pathlib import Path
from typing import Literal

from pydantic import BaseModel, ConfigDict, Field, ValidationError


class Task(BaseModel):
    model_config = ConfigDict(extra="forbid")

    name: str
    prompt: str
    check: list[str] = Field(min_length=1)
    """Decides in the end; the agents never learn about it."""
    visible: list[list[str]] = []
    """Checks of the project itself, which the router runs. Empty: whatever it detects."""


class Suite(BaseModel):
    model_config = ConfigDict(extra="forbid")

    description: str = ""
    tasks: list[Task] = Field(min_length=1)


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
    plan, review or repairs.
    """

    kind: str
    name: str

    @classmethod
    def parse(cls, text: str) -> "Variant":
        kind, _, name = text.partition(":")
        if kind not in ("agent", "profile", "direct") or not name:
            raise argparse.ArgumentTypeError("expected profile:NAME, agent:NAME or direct:NAME")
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


def create_repository(source: Path, target: Path) -> None:
    shutil.copytree(source, target)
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


def prepare(router: str, task: Task, variant: Variant, temp: Path) -> tuple[list[str], dict]:
    """Options and environment for the variant. The user's configuration stays as it is."""
    env = {**os.environ, "ROUTER_DATA_DIR": str(temp / "data")}
    direct = variant.kind == "direct"
    if direct or task.visible:
        own = configuration_file(router, env)
        text = own.read_text("utf-8") if own.is_file() else ""
        if task.visible:
            text = re.sub(r"(?ms)^\[verify\].*?(?=^\[|\Z)", "", text)
            # JSON's notation for lists of strings is also TOML's.
            commands = json.dumps([with_python(args) for args in task.visible])
            text += f"\n[verify]\ncommands = {commands}\n"
        (temp / "config").mkdir()
        (temp / "config" / "config.toml").write_text(text + (DIRECT if direct else ""), "utf-8")
        env["ROUTER_CONFIG_DIR"] = str(temp / "config")
    if direct:
        return ["--profile", "bench-direct", "--agent", variant.name], env
    return [f"--{variant.kind}", variant.name], env


def last_line(output: str) -> dict:
    lines = output.splitlines()
    return json.loads(lines[-1]) if lines else {}


def attempt(router: str, folder: Path, task: Task, variant: Variant, timeout: float) -> Attempt:
    with scratch_directory() as temp:
        repo = temp / "repo"
        create_repository(folder / task.name / "repo", repo)
        options, env = prepare(router, task, variant, temp)
        args = [router, "--json", "run", task.prompt, *options]
        started = time.monotonic()
        result = Attempt(
            task=task.name, variant=str(variant), passed=False, state="unknown", seconds=0,
            reported_usd=0, estimated_usd=0, unpriced_steps=0,
        )  # fmt: skip
        try:
            done = command(args, repo, env, timeout)
        except subprocess.TimeoutExpired:
            result.state, result.seconds = "timed out", time.monotonic() - started
            return result
        run = last_line(done.stdout)
        # The plan is the agents' work; a person would normally let it pass.
        while run.get("state") == "awaiting_plan_approval":
            left = max(1.0, timeout - (time.monotonic() - started))
            try:
                done = command([router, "--json", "approve", run["id"]], repo, env, left)
            except subprocess.TimeoutExpired:
                result.state, result.seconds = "timed out", time.monotonic() - started
                return result
            run = last_line(done.stdout)
        result.seconds = time.monotonic() - started
        if "state" not in run:
            result.state, result.note = "not started", done.stderr.strip()[-300:]
            return result
        result.state = run["state"]
        stats = json.loads(command([router, "--json", "stats"], repo, env).stdout)
        for row in stats["by_provider"]:
            result.reported_usd += row["reported_usd"]
            result.estimated_usd += row["estimated_usd"]
            result.unpriced_steps += row["unpriced_steps"]
            result.sessions += row["steps"]
            result.input_tokens += row["input_tokens"]
            result.output_tokens += row["output_tokens"]
        result.verification = (run.get("verification") or {}).get("status", "none")
        workspace = run.get("workspace")
        if run["state"] != "awaiting_final_approval" or not workspace:
            result.note = run.get("error") or ""
            return result
        worktree = Path(workspace["worktree"])
        shutil.copytree(folder / task.name / "grading", worktree, dirs_exist_ok=True)
        try:
            graded = command(with_python(task.check), worktree)
        except subprocess.TimeoutExpired:
            result.note = "the check timed out"
            return result
        result.passed = graded.returncode == 0
        if not result.passed:
            result.note = (graded.stdout + graded.stderr).strip()[-300:]
        return result


def interval(passed: int, total: int) -> tuple[float, float]:
    """95% Wilson score interval: the success rates these results are compatible with."""
    if total == 0:
        return 0.0, 1.0
    z, rate = 1.96, passed / total
    center = rate + z * z / (2 * total)
    spread = z * math.sqrt(rate * (1 - rate) / total + z * z / (4 * total * total))
    scale = 1 + z * z / total
    return max(0.0, (center - spread) / scale), min(1.0, (center + spread) / scale)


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
        "| Tokens per correct | Median time | Wrong but vouched for |",
        "|---|---|---|---|---|---|---|---|",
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
            f"| {sum(a.misjudged for a in group)} |"
        )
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
                     metavar="profile:X|agent:X|direct:X")  # fmt: skip
    run.add_argument("--repeat", type=int, default=1, help="attempts per task and variant")
    run.add_argument("--timeout", type=float, default=1800, help="seconds per attempt")
    run.add_argument("--router", default="router", help="path of the router program")
    run.add_argument("--output", type=Path, help="also append every attempt as JSON lines")
    args = parser.parse_args()
    if args.action == "report":
        try:
            print(report(args.files))
        except (OSError, ValueError) as e:
            parser.error(str(e))
        return
    router = shutil.which(args.router)
    if router is None:
        parser.error(f"{args.router} was not found")
    router = str(Path(router).resolve())
    try:
        suite = Suite.model_validate(tomllib.loads((args.suite / "suite.toml").read_text("utf-8")))
    except (OSError, tomllib.TOMLDecodeError, ValidationError) as e:
        parser.error(f"cannot use this suite: {e}")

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
    # Variants take turns, so that a slow hour of a provider affects all.
    for _ in range(args.repeat):
        for task in suite.tasks:
            for variant in args.variants:
                result = attempt(router, args.suite.resolve(), task, variant, args.timeout)
                attempts.append(result)
                failure = "WRONG" if result.ran else "NOT RUN"
                mark = "correct" if result.passed else f"{failure} ({result.state}) {result.note}"
                print(f"{variant} {task.name}: {mark} [{result.seconds:.0f} s]", file=sys.stderr)
                save(result)
    print(summary(attempts))


if __name__ == "__main__":
    main()
