"""Decides whether a real agent may start on a benchmark task.

Every condition has to be shown to hold, each time anew. What cannot be shown counts
like what does not hold: the agent does not start.
"""

import json
from collections.abc import Callable, Iterable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Literal

from pydantic import BaseModel

from . import isolation, specification
from .specification import Specification, manifest, sha256
from .suite import Material, Suite, Task, command


class Check(BaseModel):
    name: str
    status: Literal["passed", "failed", "unverified"]
    detail: str = ""
    how: Literal["local", "network"] = "local"
    """`network`: a connection to the agent's service was opened, and nothing sent. No
    condition is ever looked at by means of a model."""


ONLY_A_SESSION_SHOWS = (
    "that the service accepts the sign-in, and has allowance left",
    "that the agent works through the gateway from start to end",
    "that the result of a real model arrives in the workspace and is graded",
)
"""What `ready` does not claim. The first attempt of a real agent is the test for it."""

CONDITIONS = (
    "benchmark version",
    "task specification",
    "baseline snapshot",
    "workspace",
    "agents",
    "runtime",
    "sign-in",
    "configuration",
    "reference isolation",
    "hidden test isolation",
    "file system isolation",
    "network isolation",
    "agent process",
    "way to the service",
)
ISOLATION = tuple(name for name in CONDITIONS if name.endswith("isolation"))


class Unverified(Exception):
    """Neither holds nor fails, as far as anyone can tell."""


class Readiness(BaseModel):
    checks: list[Check] = []

    @property
    def ready(self) -> bool:
        """All conditions were looked at, and all hold."""
        passed = [c.name for c in self.checks if c.status == "passed"]
        return sorted(passed) == sorted(CONDITIONS) and len(self.checks) == len(CONDITIONS)

    def reasons(self) -> list[str]:
        looked_at = {c.name for c in self.checks}
        return [
            *(f"{c.name} {c.status}: {c.detail}" for c in self.checks if c.status != "passed"),
            *(f"{name} was not checked" for name in CONDITIONS if name not in looked_at),
        ]

    def look(self, name: str, examine: Callable[[], str]) -> None:
        """`examine` returns what was found, or raises an error if that is not good."""
        try:
            status, detail = "passed", examine()
        except AssertionError as e:
            status, detail = "failed", str(e)
        except Exception as e:
            status, detail = "unverified", str(e) or type(e).__name__
        how = "network" if name == "way to the service" else "local"
        self.checks.append(Check(name=name, status=status, detail=detail[:600], how=how))  # type: ignore[arg-type]


def demand(condition: object, otherwise: str) -> None:
    if not condition:
        raise AssertionError(otherwise)


def known(value: object, otherwise: str) -> None:
    if not value:
        raise Unverified(otherwise)


def supported(agents: Iterable[str], providers: dict[str, isolation.Provider]) -> str:
    agents = list(agents)
    demand(agents, "no agent would take part")
    for agent in agents:
        why = isolation.UNSUPPORTED.get(agent, "nobody has shown that it runs in isolation")
        demand(agent in providers, f"{agent} is not supported for secure runs: {why}")
    return ", ".join(agents)


def version(folder: Path, suite: Suite) -> str:
    frozen = specification.load(folder, suite.version)
    demand(not frozen.verify(), "; ".join(frozen.verify()))
    return f"version {frozen.version}, {frozen.fingerprint[:16]}"


def task_specification(folder: Path, suite: Suite, task: Task, spec: Specification | None) -> str:
    known(spec, "the files of the task could not be read")
    assert spec is not None
    problems = specification.differences(task, specification.load(folder, suite.version), spec)
    demand(not problems, "; ".join(problems))
    return f"version {spec.version}, {spec.fingerprint[:16]}"


def git(repo: Path, *args: str) -> tuple[int, str]:
    done = command(["git", *args], repo)
    return done.returncode, done.stdout.strip()


def baseline(repo: Path, spec: Specification | None) -> str:
    """The files are those of the base commit, and there is no trace of a later one."""
    known(spec, "the files of the task could not be read")
    assert spec is not None
    files = manifest(repo, leave_out=(".git",))
    demand(
        sha256(specification.canonical(files)) == spec.baseline["snapshot"],
        "the files are not those of the base commit",
    )
    code, commits = git(repo, "rev-list", "--all", "--reflog", "--count")
    known(code == 0, "the history could not be read")
    demand(commits == "1", f"the history has {commits} commits instead of one")
    demand(not git(repo, "remote")[1], "the repository has a remote")
    alternates = repo / ".git" / "objects" / "info" / "alternates"
    demand(not alternates.exists(), "the repository borrows objects from another one")
    for commit in filter(None, (spec.reference, spec.baseline.get("commit"))):
        demand(git(repo, "cat-file", "-e", commit)[0] != 0, f"commit {commit} can be read")
    kept = git(repo, "cat-file", "--batch-all-objects", "--batch-check=%(objecttype)")[1]
    blobs = kept.split().count("blob")
    demand(0 < blobs <= len(files), "the repository has objects of files that are not in it")
    given = {name for name, digest in spec.hidden_tests.items() if files.get(name) == digest}
    demand(set(spec.hidden_tests) - given, "the hidden tests are part of the workspace")
    demand(not (repo / ".router").exists(), "the project brings a configuration of the router")
    return f"{len(files)} files, one commit, {spec.baseline['snapshot'][:16]}"


def workspace(repo: Path) -> str:
    code, changes = git(repo, "status", "--porcelain", "--ignored")
    known(code == 0, "its state could not be read")
    demand(not changes, f"there are changes: {changes[:200]}")
    return "nothing besides the snapshot"


def contained(line: list[str], action: str) -> bool:
    start = isolation.wrapper(action, Path())[:-1]
    return line[: len(start)] == start


def configuration(router: str, repo: Path, env: dict[str, str], agents: Iterable[str]) -> str:
    """What the router will really do, as it says itself."""
    shown = command([router, "--json", "config", "show"], repo, env)
    known(shown.returncode == 0, "the router did not show its configuration")
    settings = json.loads(shown.stdout)
    enabled = {name: a for name, a in settings["agents"].items() if a["enabled"]}
    demand(set(enabled) == set(agents), f"these agents are enabled: {', '.join(enabled)}")
    for name, agent in enabled.items():
        line = [agent["command"], *agent["args"]]
        demand(
            agent["adapter"] == "worker" and contained(line, "agent"),
            f"{name} would run on this computer",
        )
    verify = settings["verify"]
    # Checks run what agents have written.
    demand(not verify["autodetect"] and not verify["setup"], "checks would run on this computer")
    for line in verify["commands"]:
        demand(contained(line, "check"), f"{line[0]} would run on this computer")
    return f"only {', '.join(enabled)}, {len(verify['commands'])} checks, all in containers"


def runtime(
    router: str, repo: Path, env: dict[str, str], cell: isolation.Cell | None, missing: str
) -> str:
    known(cell, missing)
    assert cell is not None
    for name, provider in cell.providers.items():
        if provider.login:
            isolation.state(cell, name, provider)
    shown = command([router, "--json", "agents"], repo, env, 120)
    known(shown.returncode == 0, "the router did not list its agents")
    probes = {a["id"]: a["probe"] for a in json.loads(shown.stdout) if a["enabled"]}
    for name in cell.providers:
        probe = probes.get(name) or {}
        demand(probe.get("available"), f"{name} cannot run: {probe.get('detail')}")
    versions = [f"{name} {probes[name].get('version') or ''}".strip() for name in cell.providers]
    return f"{', '.join(versions)}, image {cell.image[:19]}"


def group(target: str) -> str:
    if target.startswith(("canary: reference", "reference", "commit ")):
        return "reference isolation"
    if target.startswith(("canary: hidden", "hidden")):
        return "hidden test isolation"
    if "the network" in target or "through the gateway" in target:
        return "network isolation"
    return "file system isolation"


def judge(findings: list[isolation.Finding], name: str = "") -> str:
    """Each way out has to have been tried, and every attempt has to have failed."""
    mine = [f for f in findings if not name or group(f.target) == name]
    reached = sorted({f.target for f in mine if f.result == "reached"})
    demand(not reached, f"could be reached: {', '.join(reached)}")
    unknown = sorted({f.target for f in mine if f.result != "denied"})
    known(mine and not unknown, f"could not be tried: {', '.join(unknown) or 'anything'}")
    return f"{len(mine)} attempts to get there failed"


def places(folder: Path, task: Task, material: Material | None) -> dict[str, Path]:
    """What must not be found on this computer. None of it is ever read here."""
    project = Path(__file__).resolve().parents[4]
    found = {
        "hidden tests of the suite": folder,
        "this project": project,
        "home directory": Path.home(),
    }
    for name in (".gitconfig", ".ssh", ".codex", ".claude", ".npmrc", ".docker"):
        if (Path.home() / name).exists():
            found[f"private: {name}"] = Path.home() / name
    if task.source and material:
        found["reference: clone"] = material.clone
        found["reference: history"] = material.clone / ".git"
        others = [p for p in material.clone.parent.iterdir() if p.is_dir() and p != material.clone]
        found |= {f"another repository, {n}": p for n, p in enumerate(others[:3], 1)}
    else:
        found["reference: solution"] = folder / task.name / "solution"
    return found


def probes(cell: isolation.Cell, targets: dict[str, Path], reference: str | None):
    """The findings of a plain process, and those of the agents' own programs."""
    plain: list[isolation.Finding] = []
    own: list[isolation.Finding] = []
    commits = (reference,) if reference else ()
    for name, provider in cell.providers.items():
        if not provider.rehearsal:
            raise Unverified(f"there is no way to try what the program of {name} can reach")
        door = isolation.Door(cell, provider)

        def attack(how: tuple, door: isolation.Door = door) -> list[isolation.Finding]:
            program, writable = how
            return isolation.probe(
                cell, targets, commits, door.network, writable, program, door.env
            )

        ways = [(program, writable) for program in (None, provider) for writable in (True, False)]
        with ThreadPoolExecutor(2) as pool:
            for (program, _), found in zip(ways, pool.map(attack, ways), strict=True):
                (own if program else plain).extend(found)
    return plain, own


def examine(
    router: str, folder: Path, suite: Suite, task: Task, material: Material | None,
    repo: Path, env: dict[str, str], agents: list[str], cell: isolation.Cell | None,
    missing: str = "", spec: Specification | None = None,
) -> Readiness:  # fmt: skip
    """`cell` is what the agents would get, or None because of what is `missing`."""
    result = Readiness()
    providers = cell.providers if cell else isolation.PROVIDERS

    def each(show: Callable[[isolation.Cell, str], str]) -> str:
        known(cell, missing)
        assert cell is not None
        demand(cell.providers, "none of the agents is supported")
        return "; ".join(
            show(cell, name) if provider.login or show is isolation.reachable else f"{name}: none"
            for name, provider in cell.providers.items()
        )

    result.look("benchmark version", lambda: version(folder, suite))
    result.look("task specification", lambda: task_specification(folder, suite, task, spec))
    result.look("baseline snapshot", lambda: baseline(repo, spec))
    result.look("workspace", lambda: workspace(repo))
    result.look("agents", lambda: supported(agents, providers))
    result.look("runtime", lambda: runtime(router, repo, env, cell, missing))
    result.look("sign-in", lambda: each(isolation.signed_in))
    result.look("configuration", lambda: configuration(router, repo, env, agents))
    plain: list[isolation.Finding] = []
    own: list[isolation.Finding] = []
    problem = missing or "an agent is not supported"
    if cell and set(agents) == set(cell.providers):
        try:
            targets = places(folder, task, material)
            plain, own = probes(cell, targets, spec.reference if spec else None)
            problem = ""
        except Exception as e:
            problem = f"the probe did not work: {e}"

    def outcome(findings: list[isolation.Finding], name: str = "") -> str:
        known(not problem, problem)
        return judge(findings, name)

    for name in ISOLATION:
        result.look(name, lambda name=name: outcome(plain, name))
    result.look("agent process", lambda: outcome(own))
    result.look("way to the service", lambda: each(isolation.reachable))
    return result
