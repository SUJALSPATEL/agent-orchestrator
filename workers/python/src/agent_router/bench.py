"""Compares agents or profiles on tasks with a known way to check the result.

Every attempt gets a fresh repository and its own data directory. Grading files
are only added after the agent has finished, so it cannot fit its work to them.
Real agents cost money or subscription usage.
"""

import argparse
import json
import os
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
from pathlib import Path

from pydantic import BaseModel, ConfigDict, Field, ValidationError


class Task(BaseModel):
    model_config = ConfigDict(extra="forbid")

    name: str
    prompt: str
    check: list[str] = Field(min_length=1)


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
    note: str = ""


class Variant(BaseModel):
    """What is compared, written as `agent:codex` or `profile:economy`."""

    kind: str
    name: str

    @classmethod
    def parse(cls, text: str) -> "Variant":
        kind, _, name = text.partition(":")
        if kind not in ("agent", "profile") or not name:
            raise argparse.ArgumentTypeError("expected agent:NAME or profile:NAME")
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


def attempt(router: str, folder: Path, task: Task, variant: Variant, timeout: float) -> Attempt:
    with scratch_directory() as temp:
        repo = temp / "repo"
        create_repository(folder / task.name / "repo", repo)
        env = {**os.environ, "ROUTER_DATA_DIR": str(temp / "data")}
        started = time.monotonic()
        args = [router, "--json", "run", task.prompt, f"--{variant.kind}", variant.name]
        result = Attempt(
            task=task.name, variant=str(variant), passed=False, state="unknown", seconds=0,
            reported_usd=0, estimated_usd=0, unpriced_steps=0,
        )  # fmt: skip
        try:
            done = command(args, repo, env, timeout)
        except subprocess.TimeoutExpired:
            result.state, result.seconds = "timed out", time.monotonic() - started
            return result
        result.seconds = time.monotonic() - started
        lines = done.stdout.splitlines()
        run = json.loads(lines[-1]) if lines else {}
        if "state" not in run:
            result.state, result.note = "not started", done.stderr.strip()[-300:]
            return result
        result.state = run["state"]
        stats = json.loads(command([router, "--json", "stats"], repo, env).stdout)
        for row in stats["by_provider"]:
            result.reported_usd += row["reported_usd"]
            result.estimated_usd += row["estimated_usd"]
            result.unpriced_steps += row["unpriced_steps"]
        workspace = run.get("workspace")
        if run["state"] != "awaiting_final_approval" or not workspace:
            result.note = run.get("error") or ""
            return result
        worktree = Path(workspace["worktree"])
        shutil.copytree(folder / task.name / "grading", worktree, dirs_exist_ok=True)
        check = [sys.executable if part == "{python}" else part for part in task.check]
        try:
            graded = command(check, worktree)
        except subprocess.TimeoutExpired:
            result.note = "the check timed out"
            return result
        result.passed = graded.returncode == 0
        if not result.passed:
            result.note = (graded.stdout + graded.stderr).strip()[-300:]
        return result


def summary(attempts: list[Attempt]) -> str:
    groups: dict[str, list[Attempt]] = defaultdict(list)
    for a in attempts:
        groups[a.variant].append(a)
    lines = [
        "| Variant | Passed | Median time | Charged | Estimated | Steps without a price |",
        "|---|---|---|---|---|---|",
    ]
    for variant, group in groups.items():
        lines.append(
            f"| {variant} | {sum(a.passed for a in group)}/{len(group)} "
            f"| {statistics.median(a.seconds for a in group):.0f} s "
            f"| ${sum(a.reported_usd for a in group):.4f} "
            f"| ${sum(a.estimated_usd for a in group):.4f} "
            f"| {sum(a.unpriced_steps for a in group)} |"
        )
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(prog="router-bench", description=__doc__)
    parser.add_argument("suite", type=Path, help="directory containing suite.toml")
    parser.add_argument("variants", nargs="+", type=Variant.parse, metavar="agent:X|profile:X")
    parser.add_argument("--repeat", type=int, default=1, help="attempts per task and variant")
    parser.add_argument("--timeout", type=float, default=1800, help="seconds per attempt")
    parser.add_argument("--router", default="router", help="path of the router program")
    parser.add_argument("--output", type=Path, help="also write every attempt as JSON lines")
    args = parser.parse_args()
    router = shutil.which(args.router)
    if router is None:
        parser.error(f"{args.router} was not found")
    try:
        suite = Suite.model_validate(tomllib.loads((args.suite / "suite.toml").read_text("utf-8")))
    except (OSError, tomllib.TOMLDecodeError, ValidationError) as e:
        parser.error(f"cannot use this suite: {e}")
    attempts = []
    for _ in range(args.repeat):
        for task in suite.tasks:
            for variant in args.variants:
                result = attempt(str(Path(router).resolve()), args.suite.resolve(), task, variant,
                                 args.timeout)  # fmt: skip
                attempts.append(result)
                mark = "pass" if result.passed else f"FAIL ({result.state}) {result.note}"
                print(f"{variant} {task.name}: {mark} [{result.seconds:.0f} s]", file=sys.stderr)
                if args.output:
                    with args.output.open("a", encoding="utf-8") as file:
                        file.write(result.model_dump_json() + "\n")
    print(summary(attempts))


if __name__ == "__main__":
    main()
