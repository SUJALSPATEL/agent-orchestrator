"""Compares agents or profiles on tasks with a known way to check the result.

Every attempt gets a fresh repository and its own data directory. Grading files
are only added after the agent has finished, so it cannot fit its work to them.
A task can also be a commit of a real project: agents start from the state
before it, without the history that contains the solution, and the tests of that
commit grade their work. Real agents cost money or subscription usage, and only run
in a container in which neither the solution nor the hidden tests exist.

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
from collections import Counter, defaultdict
from collections.abc import Callable, Iterable, Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager, suppress
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import Literal

from pydantic import (
    BaseModel,
    ValidationError,
    computed_field,
    model_validator,
)

from . import image, isolation, readiness, specification
from .readiness import Check, Readiness
from .suite import Material, Suite, Task, command, create_repository


class Session(BaseModel):
    """What one agent session used, as the router recorded it. Unknown is not zero."""

    id: str
    run_id: str
    session_id: str | None = None
    """The agent's own name for it. Sessions that were continued share one."""
    role: str
    agent: str
    agent_version: str | None = None
    provider: str | None = None
    model: str | None = None
    status: str = ""
    started: str | None = None
    seconds: float | None = None
    input_tokens: int | None = None
    """Including those from a cache."""
    cached_tokens: int | None = None
    output_tokens: int | None = None
    cost_kind: Literal["reported", "estimated", "subscription", "unknown"] = "unknown"
    """`reported` is a charge that the provider stated, `estimated` what it would
    have been by some price list. The others have no price."""
    cost_usd: float | None = None

    @classmethod
    def read(cls, step: dict) -> "Session":
        usage, cost = step.get("usage") or {}, step.get("cost") or {}
        milliseconds = step.get("duration_ms")
        return cls(
            id=step["id"], started=step.get("started_at"),
            seconds=None if milliseconds is None else milliseconds / 1000,
            cost_kind=cost.get("kind", "unknown"), cost_usd=cost.get("usd"),
            **{name: step.get(name) for name in (
                "run_id", "session_id", "role", "agent", "agent_version", "provider", "model",
            )},
            status=step.get("status") or "",
            **{name: usage.get(name) for name in (
                "input_tokens", "cached_tokens", "output_tokens",
            )},
        )  # fmt: skip


def total[N: (int, float)](values: Iterable[N | None]) -> N | None:
    """`None` if nothing is known, which is different from zero."""
    known = [value for value in values if value is not None]
    return sum(known[1:], known[0]) if known else None


# The router's results after which nothing is left open about its checks.
SUITES = Path(__file__).resolve().parents[2] / "suites"
CONCLUSIVE = ("passed", "fixed", "pre_existing_failures")


class Attempt(BaseModel):
    """What is known about one attempt. Each question has a field of its own, and
    `None` means that the answer is not known: it is never taken for a yes."""

    format: int = 1
    """Records without this field are from the first version, see `_first_version`."""
    benchmark_id: str = ""
    """The invocation of `router-bench` that made this attempt."""
    attempt_id: str = ""
    run_id: str = ""
    """The router's run."""
    task: str
    variant: str
    category: str = ""
    started: str = ""
    seconds: float
    state: str
    """Where the router's run ended."""

    agent_reported_success: bool | None = None
    """The last session that changed files ended by itself and without an error."""
    hidden_tests_pass: bool | None = None
    """The hidden checks accept the result. `None`: they were not run."""
    original_tests_pass: bool | None = None
    """What passed before the change still does, by the tests from before it."""
    regressed: bool | None = None
    integrity: Literal["intact", "altered", "unknown"] | None = None
    """Whether the change was judged by the same checks as the code before it."""
    verification: str = "none"
    """The router's own conclusion from the checks that it could see."""
    new_failures: list[str] = []
    remaining_failures: list[str] = []
    """Failed before the change already."""
    approval: Literal["not reached", "automatic", "refused"] = "not reached"
    """The benchmark approves what the router has no doubts about. `refused`: the
    router wants a person to decide, or could not integrate the change."""
    human_approved: bool | None = None
    """Nobody is asked during a benchmark. For whoever looks at a result later."""
    integrated: bool = False

    usage: list[Session] = []
    """One entry for each session, in order."""
    sessions: int = 0
    input_tokens: int | None = None
    cached_tokens: int | None = None
    output_tokens: int | None = None
    reported_usd: float | None = None
    """Charged by a provider."""
    estimated_usd: float | None = None
    """Not charged: a price list applied to the tokens."""
    unpriced_steps: int = 0
    """Sessions that cost something of which no price is known."""
    models: list[str] = []
    quota: dict[str, float] = {}
    """Percent of each subscription window used up from before to after the attempt,
    by the whole account. It cannot be divided among sessions."""
    quota_unobserved: list[str] = []
    """Agents that took part, of whose subscriptions nothing is known."""
    repairs: int = 0
    findings: int = 0
    note: str = ""
    specification: dict = {}
    """Version and fingerprint of what was asked for, and hash of the hidden tests."""
    isolation: dict = {}
    """What kept the agents and the checks from the rest of the computer."""
    readiness: list[Check] = []
    """What was looked at before the agents were allowed to start."""

    @model_validator(mode="before")
    @classmethod
    def _first_version(cls, data: object) -> object:
        """Reads old records without claiming more than they say."""
        if not isinstance(data, dict) or "format" in data or "passed" not in data:
            return data
        data = dict(data)
        # Only results that had come this far were graded.
        graded = data["passed"] or data["state"] == "awaiting_final_approval"
        data["hidden_tests_pass"] = bool(data["passed"]) if graded else None
        if data.get("integrated"):
            data["approval"] = "automatic"
        elif graded:
            data["approval"] = "refused"
        for name in ("reported_usd", "estimated_usd", "input_tokens", "output_tokens"):
            # Zero was also written if nothing was known.
            data[name] = data.get(name) or None
        seen = {name.split(" ")[0] for name in data.get("quota", {})}
        agents = {model.split(" ")[0] for model in data.get("models", [])}
        data["quota_unobserved"] = sorted(agents - seen)
        return data

    def count(self, usage: list[Session]) -> None:
        """The totals say the same as the sessions, always."""
        self.usage, self.sessions = usage, len(usage)
        self.input_tokens = total(s.input_tokens for s in usage)
        self.cached_tokens = total(s.cached_tokens for s in usage)
        self.output_tokens = total(s.output_tokens for s in usage)
        self.reported_usd = total(s.cost_usd for s in usage if s.cost_kind == "reported")
        self.estimated_usd = total(s.cost_usd for s in usage if s.cost_kind == "estimated")
        self.unpriced_steps = sum(s.cost_usd is None for s in usage)
        self.repairs = sum(s.role == "debugger" for s in usage)
        self.models = sorted({
            " ".join(filter(None, (s.agent, s.agent_version, s.model or "(model not reported)")))
            for s in usage
        })  # fmt: skip

    @property
    def ran(self) -> bool:
        """Otherwise this says something about the setup and nothing about the agents."""
        return self.sessions > 0 or self.state == "timed out"

    @property
    def conclusive(self) -> bool:
        """The checks that existed before the change speak for it, and nothing against."""
        return (
            self.verification in CONCLUSIVE
            and self.original_tests_pass is True
            and self.regressed is False
            and self.integrity == "intact"
        )

    @computed_field
    @property
    def accepted(self) -> bool:
        """An engineering change that could be used as it is. Hidden checks passing is
        necessary and never sufficient."""
        return not self.missing()

    def missing(self) -> list[str]:
        """What keeps this from being an accepted change."""
        found = []
        if self.hidden_tests_pass is not True:
            failed = self.hidden_tests_pass is False
            found.append("hidden tests fail" if failed else "hidden tests were not run")
        if self.agent_reported_success is not True:
            failed = self.agent_reported_success is False
            found.append("the agent failed" if failed else "unknown whether the agent succeeded")
        if not self.conclusive:
            found.append(f"verification is not conclusive ({self.verification})")
        if not self.integrated:
            found.append("not integrated")
        return found

    @property
    def misjudged(self) -> bool:
        """The router vouched for a result that is wrong."""
        return self.verification in ("passed", "fixed") and self.hidden_tests_pass is False


class Conditions(BaseModel):
    """Starts the records of one invocation, and says what has to be the same for
    results to be comparable."""

    kind: Literal["conditions"] = "conditions"
    format: int = 1
    benchmark_id: str = ""
    suite: str
    suite_hash: str
    router: str
    router_build: str = ""
    """Hash of the program: versions do not change with every fix."""
    platform: str
    started: str
    suite_version: int | None = None
    specification: str = ""
    """Fingerprint of that version. Results of different ones answer different questions."""
    isolation: Literal["none", "container"] = "none"

    @property
    def version(self) -> int | None:
        """Records from before there were versions only say a hash. Which version that
        was is written down with the specification, not in the records."""
        known = specification.versions(SUITES / self.suite)
        named = [f.version for f in known if f.suite_hash and f.suite_hash == self.suite_hash]
        return self.suite_version or next(iter(named), None)

    @property
    def comparable(self) -> tuple[str, ...]:
        build = self.router_build or "unknown build"
        version = f"version {self.version}" if self.version else "unknown version"
        asked = f"{self.suite} {version}", self.specification[:16] or self.suite_hash
        return *asked, self.router, build, self.platform, f"isolation: {self.isolation}"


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


DIRECT = {
    "description": "One agent, one attempt",
    "explore": "never",
    "plan": "never",
    "review": "never",
    "max_repairs": 0,
    "max_review_repairs": 0,
}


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


def toml(value: object) -> str:
    """Python reads this format only. Tables become inline ones."""
    if isinstance(value, dict):
        return "{ " + ", ".join(f"{toml(str(k))} = {toml(v)}" for k, v in value.items()) + " }"
    if isinstance(value, list):
        return "[" + ", ".join(map(toml, value)) + "]"
    return json.dumps(value, ensure_ascii=False)


def in_container(line: list[str]) -> list[str]:
    """Names of programs there. The router adds options that name every test to commands
    it knows, but cannot see this one."""
    line = ["python3" if part == "{python}" else part for part in line]
    vitest = any("vitest" in part for part in line[:3])
    named = any(part.startswith("--reporter") for part in line)
    return [*line, "--reporter=verbose"] if vitest and not named else line


def isolated_settings(own: dict, task: Task, cell_file: Path, agents: list[str]) -> dict:
    """The user's choices, with every process that touches the workspace in a container.
    Agents that are not named do not exist: otherwise one could take over on this
    computer. Nor are checks looked for, which would run here."""
    settings = {k: v for k, v in own.items() if k not in ("agents", "providers", "server")}
    settings["verify"] = {
        "autodetect": False,
        "commands": [
            [*isolation.wrapper("check", cell_file), "--", *in_container(line)]
            for line in task.visible
        ],
    }
    settings["agents"] = {}
    for name in agents:
        provider = isolation.PROVIDERS.get(name)
        if provider is None:
            continue
        chosen = dict(own.get("agents", {}).get(name, {}))
        options = {k: v for k, v in chosen.pop("options", {}).items() if k != "executable"}
        command, *args = isolation.wrapper("agent", cell_file)
        settings["agents"][name] = chosen | {
            "enabled": True, "adapter": "worker", "command": command, "args": args,
            "pass_env": [], "options": options | {"capabilities": provider.capabilities},
        }  # fmt: skip
    return settings


def prepare(
    router: str, task: Task, variant: Variant, temp: Path, material: Material,
    cell_file: Path | None = None, agents: list[str] | None = None,
) -> tuple[list[str], dict]:  # fmt: skip
    """Options and environment for the variant. The user's configuration stays as it is.
    With `cell_file`, `agents` and checks run in containers."""
    env = {**os.environ, "ROUTER_DATA_DIR": str(temp / "data")}
    replay = variant.kind == "replay"
    direct = variant.kind == "direct" or replay
    if direct or task.visible or cell_file:
        own = configuration_file(router, env)
        # A replay must not be able to reach agents that cost something.
        settings = tomllib.loads(own.read_text("utf-8")) if own.is_file() and not replay else {}
        if cell_file:
            settings = isolated_settings(settings, task, cell_file, agents or [])
        elif task.visible:
            settings["verify"] = {"commands": [with_python(args) for args in task.visible]}
            if copies := material.dependencies():
                setup = [[sys.executable, "-c", COPY, str(a), b] for a, b in copies]
                settings["verify"]["setup"] = setup
        if replay:
            files = temp / "replay"
            files.mkdir()
            if variant.name == "solution":
                material.solve(files)
            settings.setdefault("agents", {})["replay"] = {
                "enabled": True, "adapter": "worker", "command": sys.executable,
                "args": ["-m", "agent_router.replay"], "cost_tier": "free",
                "options": {"capabilities": ["file_editing"], "files": str(files)},
            }  # fmt: skip
        if direct:
            settings.setdefault("profiles", {})["bench-direct"] = DIRECT
        (temp / "config").mkdir()
        text = "".join(f"{toml(name)} = {toml(value)}\n" for name, value in settings.items())
        (temp / "config" / "config.toml").write_text(text, "utf-8")
        env["ROUTER_CONFIG_DIR"] = str(temp / "config")
    if direct:
        agent = "replay" if replay else variant.name
        return ["--profile", "bench-direct", "--agent", agent], env
    return [f"--{variant.kind}", variant.name], env


def participants(router: str, variant: Variant, temp: Path) -> list[str]:
    """Agents that a variant may use. A replay is no agent: it copies files."""
    if variant.kind != "profile":
        return [] if variant.kind == "replay" else [variant.name]
    env = {**os.environ, "ROUTER_DATA_DIR": str(temp / "data")}
    file = configuration_file(router, env)
    own = tomllib.loads(file.read_text("utf-8")) if file.is_file() else {}
    return sorted(name for name, a in own.get("agents", {}).items() if a.get("enabled"))


@dataclass
class Stage:
    """Everything that an attempt needs, before anybody has worked on it."""

    temp: Path
    repo: Path
    material: Material
    options: list[str]
    env: dict[str, str]
    spec: specification.Specification | None
    cell: isolation.Cell | None
    gate: Readiness


@contextmanager
def stage(
    router: str, folder: Path, suite: Suite, task: Task, variant: Variant,
    sources: Path | None, isolated: bool, attempt_id: str, timeout: float,
) -> Iterator[Stage]:  # fmt: skip
    """For real agents this also looks whether they may start, see `readiness`."""
    paid = variant.kind != "replay"
    with scratch_directory() as temp, ExitStack() as locks:
        repo, material = temp / "repo", Material(task, folder, sources)
        create_repository(material, repo)
        spec, cell, missing = None, None, ""
        with suppress(OSError, RuntimeError):
            spec = specification.specify(task, folder, sources)
        agents = participants(router, variant, temp)
        if isolated:
            try:
                for left, notes in isolation.sweep().items():
                    print(f"cleaned up after attempt {left}. {' '.join(notes)}", file=sys.stderr)
                # Tells others that this attempt is alive.
                locks.enter_context(isolation.held(attempt_id))
                for name in agents:
                    # A sign-in is renewed by whoever uses it, so only one may at a time.
                    provider = isolation.PROVIDERS.get(name)
                    if provider and provider.login:
                        lock = isolation.held(f"login-{name}")
                        if not locks.enter_context(lock):
                            raise LookupError(f"another benchmark uses the sign-in of {name}")
                if spec is None:
                    raise LookupError("the files of the task could not be read")
                shutil.copytree(repo / ".git", temp / "baseline")
                cell = isolation.Cell(
                    attempt=attempt_id, image=image.find(spec), folder=temp,
                    baseline=temp / "baseline", seconds=int(timeout),
                    providers={a: p for a, p in isolation.PROVIDERS.items() if a in agents},
                )  # fmt: skip
                (temp / "cell.json").write_text(cell.model_dump_json(), "utf-8")
            except FileNotFoundError:
                missing = "Docker is not installed"
            except (LookupError, OSError, RuntimeError, subprocess.TimeoutExpired) as e:
                missing = str(e.args[0] if e.args else e)
        file = temp / "cell.json" if isolated else None
        options, env = prepare(router, task, variant, temp, material, file, agents)
        try:
            gate = Readiness()
            if paid:
                gate = readiness.examine(
                    router, folder, suite, task, material, repo, env, agents, cell, missing, spec
                )
            elif missing:
                raise RuntimeError(missing)
            yield Stage(temp, repo, material, options, env, spec, cell, gate)
        finally:
            if cell:
                for note in isolation.close(cell.attempt, cell.providers):
                    print(f"attempt {cell.attempt}: {note}", file=sys.stderr)


def last_line(output: str) -> dict:
    lines = output.splitlines()
    return json.loads(lines[-1]) if lines else {}


def ask(router: str, args: list[str], repo: Path, env: dict[str, str]):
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
    listed = ask(router, ["runs"], repo, env)
    runs = [run["id"] for run in listed] if isinstance(listed, list) else []
    result.run_id = runs[0] if len(runs) == 1 else " ".join(runs)
    steps = [
        step for run in runs for step in ask(router, ["inspect", run], repo, env).get("steps", [])
    ]
    result.count([Session.read(step) for step in steps])
    writing = [s.status for s in result.usage if s.role in ("implementer", "debugger")]
    result.agent_reported_success = writing[-1] == "succeeded" if writing else None


def note_run(result: Attempt, run: dict) -> None:
    result.state = run["state"]
    verification = run.get("verification") or {}
    result.verification = verification.get("status", "none")
    for name in ("original_tests_pass", "regressed", "integrity"):
        setattr(result, name, verification.get(name))
    result.new_failures = (verification.get("new_failures") or [])[:50]
    result.remaining_failures = (verification.get("remaining_failures") or [])[:50]
    result.findings = len((run.get("review") or {}).get("findings") or [])


SECRET = re.compile(r"(?i)key|token|secret|passw|credential|auth")


def grading_environment() -> dict[str, str]:
    """Without secrets: the code being checked was written by an agent."""
    kept = {name: value for name, value in os.environ.items() if not SECRET.search(name)}
    return {**kept, "NO_COLOR": "1", "CI": "1", "PYTHONDONTWRITEBYTECODE": "1"}


def plain(text: str) -> str:
    return re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", text).strip()


def grade(ready: Stage, task: Task, graded: Path) -> subprocess.CompletedProcess[str]:
    """Only now do the hidden tests come into being, after the last agent has ended. In
    isolation they never enter the workspace, but a copy of it in another container."""
    if ready.cell is None:
        ready.material.grade(graded)
        return command(with_python(task.check), graded, grading_environment(), 600)
    hidden = ready.temp / "hidden"
    hidden.mkdir()
    ready.material.add_tests(hidden)
    line = isolation.check_command(ready.cell, graded, in_container(task.check), hidden)
    return command(line, ready.temp, None, 600)


def attempt(
    router: str, folder: Path, suite: Suite, task: Task, variant: Variant, timeout: float,
    sources: Path | None = None, windows: Windows | None = None,
    benchmark_id: str = "", evidence: Path | None = None, isolated: bool = False,
) -> Attempt:  # fmt: skip
    """`windows` carries what is known about subscriptions from one attempt to the
    next. The change and all results are kept below `evidence`. Real agents are always
    `isolated`, and do not start unless everything about that has been shown to work."""
    isolated = isolated or variant.kind != "replay"
    windows = {} if windows is None else windows
    result = Attempt(
        format=3, benchmark_id=benchmark_id, attempt_id=uuid.uuid4().hex[:12],
        task=task.name, variant=str(variant), category=task.category, state="unknown",
        started=now(), seconds=0,
    )  # fmt: skip

    def keep(name: str, text: str) -> None:
        if evidence:
            folder = evidence / result.attempt_id
            folder.mkdir(parents=True, exist_ok=True)
            (folder / name).write_text(text, "utf-8", newline="\n")

    with stage(
        router, folder, suite, task, variant, sources, isolated, result.attempt_id, timeout
    ) as ready:
        repo, cell, env = ready.repo, ready.cell, ready.env
        if spec := ready.spec:
            result.specification = {
                "suite_version": suite.version, "version": spec.version,
                "fingerprint": spec.fingerprint, "hidden_tests": spec.hidden_manifest,
                "baseline": spec.baseline["snapshot"],
            }  # fmt: skip
        result.isolation = cell.describe() if cell else {"kind": "none"}
        result.readiness = ready.gate.checks
        paid = variant.kind != "replay"
        if paid and not ready.gate.ready:
            result.state, result.note = "refused", "\n".join(ready.gate.reasons())
            return result
        if paid:
            windows.update(quota(router, repo, env))
        started = time.monotonic()

        def step(*args: str) -> subprocess.CompletedProcess[str]:
            left = max(1.0, timeout - (time.monotonic() - started))
            return command([router, "--json", *args], repo, env, left)

        run: dict = {}
        try:
            done = step("run", task.prompt, *ready.options)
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
            seen = {name.split(" ")[0] for name in result.quota}
            result.quota_unobserved = sorted({s.agent for s in result.usage} - seen)
        if result.state == "timed out":
            return result
        if cell:
            # Whatever an agent has started ends here, before anything is looked at.
            try:
                isolation.end(cell.attempt)
                problem = isolation.leaked(cell)
            except (RuntimeError, OSError, subprocess.TimeoutExpired) as e:
                problem = f"the end of the agents could not be ensured: {e}"
            if problem:
                result.state, result.note = "sign-in at risk", problem
                return result
        if "state" not in run:
            result.state, result.note = "not started", plain(done.stderr)[-300:]
            return result
        note_run(result, run)
        workspace = run.get("workspace")
        if run["state"] != "awaiting_final_approval" or not workspace:
            result.note = run.get("error") or ""
            keep("run.json", json.dumps(ask(router, ["inspect", run["id"]], repo, env), indent=1))
            return result
        keep("change.diff", ask(router, ["diff", run["id"]], repo, env).get("diff", ""))
        graded = Path(workspace["worktree"])
        # Whoever only trusts the router would accept whatever it has no doubts about.
        approval = command([router, "approve", run["id"]], repo, env, 600)
        if approval.returncode == 0:
            result.approval, result.integrated, graded = "automatic", True, repo
        else:
            result.approval = "refused"
            result.note = f"held back: {plain(approval.stdout + approval.stderr)[:600]}"
        final = ask(router, ["inspect", run["id"]], repo, env)
        result.state = (final.get("run") or run)["state"]
        keep("run.json", json.dumps(final, indent=1))
        try:
            check = grade(ready, task, graded)
        except subprocess.TimeoutExpired:
            result.note = (
                f"{result.note}\nthe hidden check timed out, so it decided nothing".strip()
            )
            return result
        output = plain(check.stdout + check.stderr)
        keep("hidden.txt", output)
        if cell and check.returncode in isolation.UNDECIDED:
            why = f"the hidden check ended with code {check.returncode}, so it decided nothing"
            result.note = f"{result.note}\n{why}: {output[-300:]}".strip()
            return result
        result.hidden_tests_pass = check.returncode == 0
        if not result.hidden_tests_pass:
            result.note = f"{result.note}\n{output[-300:]}".strip()
        return result


def now() -> str:
    return datetime.now(UTC).isoformat(timespec="seconds")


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


def tally(values: list[bool | None]) -> str:
    """ "2/3", and separately how many are not known."""
    known = [value for value in values if value is not None]
    parts = [f"{sum(known)}/{len(known)}"] if known else []
    if unknown := len(values) - len(known):
        parts.append(f"{unknown} unknown")
    return ", ".join(parts)


def money(group: list[Attempt], per: int = 1) -> str:
    """Charges, estimates and what is unknown, never as one number."""
    parts = []
    if charged := total(a.reported_usd for a in group):
        parts.append(f"${charged / per:.4f} charged")
    if estimated := total(a.estimated_usd for a in group):
        parts.append(f"${estimated / per:.4f} estimated")
    if unpriced := sum(a.unpriced_steps for a in group):
        parts.append(f"unknown for {unpriced} of {sum(a.sessions for a in group)} sessions")
    return " + ".join(parts) or "$0"


def tokens(group: list[Attempt], name: str) -> str:
    values = [getattr(a, name) for a in group]
    known = total(values)
    if known is None:
        return "not reported"
    silent = any(value is None for value in values) or any(
        getattr(s, name) is None for a in group for s in a.usage
    )
    return f"{'more than ' if silent else ''}{known:,}"


def details(groups: dict[str, list[Attempt]]) -> list[str]:
    lines = []
    tasks = list(dict.fromkeys(a.task for group in groups.values() for a in group))
    if len(tasks) > 1:
        header = ["", "Hidden tests pass:", "", f"| Task | {' | '.join(groups)} |"]
        lines += [*header, "|---|" + "---|" * len(groups)]
        for task in tasks:
            chosen = [
                [a.hidden_tests_pass is True for a in group if a.task == task]
                for group in groups.values()
            ]
            cells = [f"{sum(c)}/{len(c)}" if c else "" for c in chosen]
            lines.append(f"| {task} | {' | '.join(cells)} |")
    for variant, group in groups.items():
        reasons = Counter(reason for a in group for reason in a.missing())
        if reasons:
            listed = "; ".join(f"{reason} ({count})" for reason, count in reasons.items())
            lines += ["", f"Not accepted in {variant}: {listed}."]
        windows: dict[str, float] = defaultdict(float)
        for a in group:
            for name, percent in a.quota.items():
                windows[name] += percent
        spent = [f"{percent:g}% of {name}" for name, percent in windows.items()]
        spent += [f"unknown for {name}" for name in sorted({
            name for a in group for name in a.quota_unobserved
        })]  # fmt: skip
        if spent:
            text = f"Subscriptions while {variant} ran, by the whole account: {', '.join(spent)}."
            lines += ["", text]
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
        "| Variant | Accepted changes | Hidden tests pass | Plausible rate | Original tests pass "
        "| Regressed | Router's verdict | Wrong but vouched for | Integrated | Repairs "
        "| Median time |",
        "|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    used_up = [
        "",
        "All attempts together, also those that failed:",
        "",
        "| Variant | Sessions | Input tokens | of these cached | Output tokens | Cost "
        "| Cost per result that passes the hidden tests |",
        "|---|---|---|---|---|---|---|",
    ]
    ranges = {}
    for variant, group in groups.items():
        passed = sum(a.hidden_tests_pass is True for a in group)
        low, high = ranges[variant] = interval(passed, len(group))
        verdicts = Counter(a.verification.replace("_", " ") for a in group)
        lines.append(
            f"| {variant} | {sum(a.accepted for a in group)}/{len(group)} "
            f"| {tally([a.hidden_tests_pass for a in group])} | {low:.0%} to {high:.0%} "
            f"| {tally([a.original_tests_pass for a in group])} "
            f"| {tally([a.regressed for a in group])} "
            f"| {', '.join(f'{count} {name}' for name, count in verdicts.items())} "
            f"| {sum(a.misjudged for a in group)} "
            f"| {sum(a.integrated for a in group)}/{len(group)} "
            f"| {sum(a.repairs for a in group)} "
            f"| {statistics.median(a.seconds for a in group):.0f} s |"
        )
        used_up.append(
            f"| {variant} | {sum(a.sessions for a in group)} | {tokens(group, 'input_tokens')} "
            f"| {tokens(group, 'cached_tokens')} | {tokens(group, 'output_tokens')} "
            f"| {money(group)} | {money(group, passed) if passed else 'no such result'} |"
        )
    lines += used_up + details(groups)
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
        # What is frozen there does not change what a suite asks for.
        ignored = {"__pycache__", specification.FOLDER} & set(file.parts)
        if file.is_file() and not ignored:
            content = file.read_bytes().replace(b"\r\n", b"\n")
            digest.update(f"{file.relative_to(folder).as_posix()}\0{len(content)}\0".encode())
            digest.update(content)
    return digest.hexdigest()[:16]


def read_results(files: list[Path]) -> list[tuple[Conditions | None, list[Attempt]]]:
    """The attempts of each invocation. Several can be in one file."""
    found: list[tuple[Conditions | None, list[Attempt]]] = []
    seen = set()
    for file in files:
        current = None
        for line in filter(str.strip, file.read_text("utf-8").splitlines()):
            data = json.loads(line)
            if data.get("kind") == "conditions":
                current = (Conditions.model_validate(data), [])
                found.append(current)
                continue
            record = Attempt.model_validate(data)
            # The same file twice, or a copy of it, is no further evidence.
            if (key := record.attempt_id or line) in seen:
                continue
            seen.add(key)
            named = [f for f in found if f[0] and f[0].benchmark_id == record.benchmark_id]
            # Two that write to one file at once take turns there.
            place = named[-1] if record.benchmark_id and named else current
            if place is None:
                place = current = (None, [])
                found.append(place)
            place[1].append(record)
    return [group for group in found if group[1]]


def report(files: list[Path], together: bool = False) -> str:
    """Summarizes saved results: each invocation by itself, or all of them
    `together` provided that they can be compared."""
    found = read_results(files)
    if not found:
        raise ValueError("there are no results")
    parts = []
    if together:
        same = {c.comparable if c else ("unknown conditions",) for c, _ in found}
        if len(same) > 1:
            listed = "\n".join(f"- {', '.join(c)}" for c in sorted(same))
            raise ValueError(f"the results were obtained under different conditions:\n{listed}")
        everything = [a for _, group in found for a in group]
        title = f"{len(found)} invocations together\n{', '.join(same.pop())}"
        parts.append(f"{title}\n\n{summary(everything)}")
    else:
        for conditions, group in found:
            title = "Unknown conditions"
            if conditions:
                name = conditions.benchmark_id or "without an id"
                title = f"Benchmark {name}, started {conditions.started}\n"
                title += ", ".join(conditions.comparable)
            parts.append(f"{title}\n\n{summary(group)}")
    for suite, version in sorted({(c.suite, c.version) for c, _ in found if c and c.version}):
        later = [f for f in specification.versions(SUITES / suite) if f.version > version]
        if later:
            changes = " ".join(f"Version {f.version}: {f.note}" for f in later)
            parts.append(
                f"Results of {suite} version {version} belong to an earlier benchmark and cannot "
                f"be compared with later ones. {changes}"
            )
    if any(a.format < 2 for _, group in found for a in group):
        parts.append(
            "Some of these records are from the first version of router-bench. It did not record "
            "what is shown as unknown, nor single sessions and cached tokens. Its verdict "
            '"inconclusive" may also stem from tests that the runner had not mentioned by name.'
        )
    return "\n\n".join(parts)


def account(action: str, agent: str) -> int:
    """Signs an agent in or out, for isolated runs only."""
    provider = isolation.PROVIDERS[agent]
    with isolation.held(f"login-{agent}") as free:
        if not free:
            raise RuntimeError(f"a benchmark uses the sign-in of {agent}; wait until it has ended")
        # Attempts that were cut short may still have copies of the sign-in.
        isolation.sweep()
        volume = isolation.volume(agent)
        exists = isolation.docker("volume", "inspect", volume).returncode == 0
        if action == "logout" and not exists:
            print(f"{agent} is not signed in there")
            return 0
        if action == "logout":
            try:
                line = image.account_command(agent, image.any_image(), provider.sign_out)
                subprocess.run(line)
            except LookupError:
                print(f"{agent} cannot sign out by itself without an image")
            isolation.must(isolation.docker("volume", "rm", volume))
            print(
                "Removed here. Whether the session has ended shows in the settings of your account."
            )
            return 0
        line = image.account_command(agent, image.any_image(), provider.sign_in)
        code = subprocess.run(line).returncode
        if code != 0 and not exists:
            isolation.docker("volume", "rm", volume)
        return code


def clean() -> int:
    closed = isolation.sweep()
    for attempt_id, notes in closed.items():
        print(f"{attempt_id}: {'; '.join(notes) or 'removed'}")
    print(f"{len(closed)} attempts had been cut short; those that run were left alone")
    return 1 if any(closed.values()) else 0


def main() -> None:
    parser = argparse.ArgumentParser(prog="router-bench", description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    shown = commands.add_parser("report", help="summarize results saved with --output")
    shown.add_argument("files", type=Path, nargs="+")
    shown.add_argument("--together", action="store_true",
                       help="add up all invocations instead of showing each by itself")  # fmt: skip
    run = commands.add_parser("run", help="let agents work on a suite; this costs usage")
    run.add_argument("suite", type=Path, help="directory containing suite.toml")
    run.add_argument("variants", nargs="+", type=Variant.parse,
                     metavar="profile:X|agent:X|direct:X|replay:X")  # fmt: skip
    run.add_argument("--repeat", type=int, default=1, help="attempts per task and variant")
    run.add_argument("--timeout", type=float, default=1800, help="seconds per attempt")
    run.add_argument("--router", default="router", help="path of the router program")
    run.add_argument(
        "--output",
        type=Path,
        help="also append every attempt as JSON lines, "
        "and keep each change and its results in a directory of that name",
    )
    run.add_argument("--isolated", action="store_true",
                     help="use containers for a replay too; real agents always do")  # fmt: skip
    ready = commands.add_parser("ready", help="say whether real agents may start; this is free")
    ready.add_argument("suite", type=Path, help="directory containing suite.toml")
    ready.add_argument(
        "variants", nargs="+", type=Variant.parse, metavar="profile:X|agent:X|direct:X"
    )
    ready.add_argument("--router", default="router", help="path of the router program")
    images = commands.add_parser(
        "image", help="build what agents run in; downloads about 0.3 GB, fills 1.7 GB"
    )
    images.add_argument("suite", type=Path, help="directory containing suite.toml")
    images.add_argument("--plan", action="store_true", help="only say what would be built")
    login = commands.add_parser("login", help="sign an agent in for isolated runs only")
    login.add_argument("agent", choices=sorted(isolation.PROVIDERS))
    logout = commands.add_parser("logout", help="remove the sign-in for isolated runs")
    logout.add_argument("agent", choices=sorted(isolation.PROVIDERS))
    commands.add_parser("clean", help="remove what attempts have left that were cut short")
    checked = commands.add_parser("check", help="test the tasks of a suite; this is free")
    checked.add_argument("suite", type=Path, help="directory containing suite.toml")
    checked.add_argument("--jobs", type=int, default=2, help="tasks to check at once")
    frozen = commands.add_parser("freeze", help="store the specification of a new version")
    frozen.add_argument("suite", type=Path, help="directory containing suite.toml")
    frozen.add_argument("--sources", type=Path, help="directory of your clones")
    frozen.add_argument("--note", default="", help="what changed, and why")
    for command_parser in (run, checked, ready, images):
        command_parser.add_argument("--task", action="append", help="only this task; repeatable")
        command_parser.add_argument("--sources", type=Path, help="directory of your clones")
    args = parser.parse_args()
    if args.action == "report":
        try:
            print(report(args.files, args.together))
        except (OSError, ValueError) as e:
            parser.error(str(e))
        return
    if args.action in ("login", "logout", "clean"):
        try:
            sys.exit(clean() if args.action == "clean" else account(args.action, args.agent))
        except FileNotFoundError:
            parser.error("Docker is not installed")
        except (LookupError, RuntimeError) as e:
            parser.error(str(e))
    try:
        suite = Suite.read(args.suite)
    except (OSError, tomllib.TOMLDecodeError, ValidationError) as e:
        parser.error(f"cannot use this suite: {e}")
    if args.action == "freeze":
        try:
            print(specification.freeze(args.suite, suite, args.sources, args.note))
        except (OSError, RuntimeError, ValueError) as e:
            parser.error(str(e))
        return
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
    if args.action == "image":
        built = {}
        for task in suite.tasks:
            spec = specification.specify(task, folder, sources)
            built.setdefault(image.name(spec), []).append((task, spec))
        for name, users in built.items():
            print(f"{name} for {', '.join(task.name for task, _ in users)}", flush=True)
            task, spec = users[0]
            try:
                print(f"  exists already: {image.find(spec)[:19]}")
                continue
            except FileNotFoundError:
                parser.error("Docker is not installed")
            except LookupError as e:
                print(f"  {e}", flush=True)
            if not args.plan:
                try:
                    image.build(spec, Material(task, folder, sources))
                except RuntimeError as e:
                    parser.error(str(e))
        enough, said = image.room(first=True)
        print(f"{said} for a first image{'' if enough else ': NOT ENOUGH'}")
        return
    router = shutil.which(args.router)
    if router is None:
        parser.error(f"{args.router} was not found")
    router = str(Path(router).resolve())

    if args.action == "ready":
        good = True
        for task in suite.tasks:
            for variant in args.variants:
                attempt_id = uuid.uuid4().hex[:12]
                with stage(
                    router, folder, suite, task, variant, sources, True, attempt_id, 600
                ) as s:
                    good = good and s.gate.ready
                    print(f"{variant} {task.name}: {'ready' if s.gate.ready else 'refused'}")
                    for c in s.gate.checks:
                        print(f"  {c.status:10} {c.how:7} {c.name}: {c.detail}")
        print("\nNo model took part. Only a session, which uses your allowance, can show:")
        for unknown in readiness.ONLY_A_SESSION_SHOWS:
            print(f"  - {unknown}")
        sys.exit(0 if good else 1)

    fingerprint = ""
    with suppress(ValueError, OSError):
        fingerprint = specification.load(folder, suite.version).fingerprint
    if args.output and args.output.exists():
        for conditions, _ in read_results([args.output]):
            if conditions is None or conditions.specification != fingerprint:
                parser.error(
                    f"{args.output} has results of another version of the benchmark, which "
                    "stay as they are; choose another file"
                )

    def save(record: BaseModel) -> None:
        if args.output:
            with args.output.open("a", encoding="utf-8") as file:
                file.write(record.model_dump_json() + "\n")

    benchmark_id = uuid.uuid4().hex[:12]
    # Within one invocation everything runs under the same conditions.
    isolated = args.isolated or any(v.kind != "replay" for v in args.variants)
    evidence = args.output and args.output.with_name(f"{args.output.stem}-evidence")
    save(Conditions(
        format=3, benchmark_id=benchmark_id, suite=folder.name,
        suite_version=suite.version, specification=fingerprint,
        isolation="container" if isolated else "none",
        suite_hash=suite_hash(args.suite),
        router=command([router, "--version"], Path.cwd()).stdout.strip(),
        router_build=hashlib.sha256(Path(router).read_bytes()).hexdigest()[:16],
        platform=platform.system(), started=now(),
    ))  # fmt: skip
    attempts = []
    windows: Windows = {}
    # Variants take turns, so that a slow hour of a provider affects all.
    for _ in range(args.repeat):
        for task in suite.tasks:
            for variant in args.variants:
                result = attempt(
                    router, folder, suite, task, variant, args.timeout, sources, windows,
                    benchmark_id, evidence, isolated,
                )  # fmt: skip
                attempts.append(result)
                verdict = "accepted" if result.accepted else "; ".join(result.missing())
                mark = f"{verdict if result.ran else 'not run'} ({result.state}) {result.note}"
                print(f"{variant} {task.name}: {mark} [{result.seconds:.0f} s]", file=sys.stderr)
                save(result)
    print(summary(attempts))
    if any(a.state == "refused" for a in attempts):
        sys.exit(1)


if __name__ == "__main__":
    main()
