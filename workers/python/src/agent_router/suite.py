"""What a benchmark task consists of, and where its files come from."""

import io
import shutil
import subprocess
import tarfile
import tomllib
from pathlib import Path
from typing import Literal

from pydantic import BaseModel, ConfigDict, Field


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


class Amendment(BaseModel):
    """A place where the tests of a commit demand something that nobody could know.

    The commit stays as it is. What is asked for instead, and why, is written down
    here, and becomes part of the task's specification.
    """

    model_config = ConfigDict(extra="forbid")

    file: str
    old: str = Field(min_length=1)
    """Occurs exactly once."""
    new: str
    basis: Literal["internal", "contract"]
    """`internal`: an implementation detail, no longer demanded. `contract`: demanded
    as far as the project documents it."""
    reason: str = Field(min_length=1)


class Criterion(BaseModel):
    """What the hidden tests demand, and where that is said."""

    model_config = ConfigDict(extra="forbid")

    requirement: str
    basis: Literal["task", "contract"]
    """Stated by the task, or by the project before the change."""
    source: str
    tests: list[str] = Field(min_length=1)


class Task(BaseModel):
    model_config = ConfigDict(extra="forbid")

    version: int = Field(default=1, ge=1)
    """Changes with everything that agents are told or judged by."""

    name: str
    prompt: str
    category: str = ""
    source: Source | None = None
    """Without it, `repo`, `grading` and `solution` are directories of the suite. With it,
    there may be a `grading` with further tests."""
    check: list[str] = Field(min_length=1)
    """Decides in the end; the agents never learn about it."""
    visible: list[list[str]] = []
    """Checks of the project itself, which the router runs. Empty: whatever it detects."""
    amendments: list[Amendment] = []
    criteria: list[Criterion] = []


class Suite(BaseModel):
    model_config = ConfigDict(extra="forbid")

    version: int = Field(default=1, ge=1)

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
        self.amendments = task.amendments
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

    def add_tests(self, target: Path) -> None:
        """The hidden tests, as they are used."""
        if self.source:
            self._extract(self.source.commit, target, self.source.tests)
        # For a commit: tests of what the task says and the commit's own tests leave out.
        if not self.source or (self.folder / "grading").is_dir():
            shutil.copytree(self.folder / "grading", target, dirs_exist_ok=True)
        for change in self.amendments:
            file = target / change.file
            text = file.read_text("utf-8")
            if (found := text.count(change.old)) != 1:
                raise RuntimeError(f"an amendment of {change.file} fits {found} places, not one")
            file.write_text(text.replace(change.old, change.new), "utf-8", newline="\n")

    def grade(self, target: Path) -> None:
        """Adds what the check needs."""
        self.add_tests(target)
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
    # Files as they were committed: in a container, a script with the ends of lines that
    # Windows may prefer does not even start.
    settings = [["config", "core.autocrlf", "false"], ["config", "core.eol", "lf"]]
    for args in (["init", "-q"], *settings, ["add", "."], [*identity, "commit", "-qm", "Start"]):
        done = command(["git", *args], target)
        if done.returncode != 0:
            raise RuntimeError(f"git {args[0]} failed: {done.stderr.strip()}")
