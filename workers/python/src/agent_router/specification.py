"""Freezes what a benchmark task asks for, so that results stay comparable.

Every task has a version. Its specification records everything that decides about
a result: what agents are told, the files they start from, and the hidden tests,
by their hashes. Specifications are stored next to the suite and never change;
whoever changes a task has to raise its version and freeze a new one.
"""

import hashlib
import json
import tempfile
from pathlib import Path
from typing import Any

from pydantic import BaseModel, ConfigDict

from .suite import Material, Suite, Task, git

FOLDER = "specifications"


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def canonical(value: Any) -> bytes:
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()


def manifest(root: Path, leave_out: tuple[str, ...] = ()) -> dict[str, str]:
    """The files below `root` with their hashes. A link counts as what it says."""
    found = {}
    for folder, folders, files in root.walk():
        folders[:] = [name for name in folders if name != "__pycache__"]
        links = [name for name in folders if (folder / name).is_symlink()]
        folders[:] = [name for name in folders if name not in links]
        if folder == root:
            folders[:] = [name for name in folders if name not in leave_out]
        for name in [*files, *links]:
            path = folder / name
            place = path.relative_to(root).as_posix()
            is_link = path.is_symlink()
            content = b"link to " + str(path.readlink()).encode() if is_link else path.read_bytes()
            if not is_link and b"\0" not in content[:8000]:
                # A checkout may have converted the line ends of text.
                content = content.replace(b"\r\n", b"\n")
            found[place] = sha256(content)
    return dict(sorted(found.items()))


class Specification(BaseModel):
    """One version of one task. Nothing in here changes once it is stored."""

    model_config = ConfigDict(extra="forbid", frozen=True)

    task: str
    version: int
    category: str
    prompt: str
    acceptance: dict[str, Any]
    """The check that decides, changes to the original tests with their reasons, and
    where each requirement comes from."""
    hidden_tests: dict[str, str]
    """Hash of each file as it is used, after the amendments."""
    baseline: dict[str, Any]
    """The commit that agents start from, and the hash of its files."""
    reference: str | None
    """The commit that solved the task."""
    environment: dict[str, Any]
    """The project's own checks, and what has to be installed for them."""

    @property
    def fingerprint(self) -> str:
        return sha256(canonical(self.model_dump(mode="json")))

    @property
    def hidden_manifest(self) -> str:
        return sha256(canonical(self.hidden_tests))


class Frozen(BaseModel):
    """All specifications of one version of a suite."""

    model_config = ConfigDict(extra="forbid")

    suite: str
    version: int
    note: str = ""
    suite_hash: str = ""
    """How records from before there were specifications name this version."""
    fingerprint: str
    fingerprints: dict[str, str]
    tasks: list[Specification]

    def verify(self) -> list[str]:
        """Whether the stored file is what was frozen."""
        found = {spec.task: spec.fingerprint for spec in self.tasks}
        problems = [
            f"{name}: the stored specification was altered"
            for name in sorted(found.keys() | self.fingerprints.keys())
            if found.get(name) != self.fingerprints.get(name)
        ]
        if suite_fingerprint(self.fingerprints) != self.fingerprint:
            problems.append("the fingerprint of the suite does not fit its tasks")
        return problems


def suite_fingerprint(fingerprints: dict[str, str]) -> str:
    return sha256(canonical(fingerprints))


def told(task: Task) -> dict[str, Any]:
    """What the suite itself says. The rest can only be read from the sources."""
    acceptance = {
        "check": task.check,
        "amendments": [a.model_dump() for a in task.amendments],
        "criteria": [c.model_dump() for c in task.criteria],
    }
    source = task.source
    return {
        "task": task.name,
        "version": task.version,
        "category": task.category,
        "prompt": task.prompt,
        "acceptance": acceptance,
        "reference": source.commit if source else None,
        "environment": {
            "visible": task.visible,
            "dependencies": source.dependencies if source else [],
        },
    }


def specify(task: Task, folder: Path, sources: Path | None) -> Specification:
    """Reads the files that the task really consists of."""
    material = Material(task, folder, sources)
    with tempfile.TemporaryDirectory(prefix="router-spec-") as temp:
        start, hidden = Path(temp) / "start", Path(temp) / "hidden"
        material.start(start)
        hidden.mkdir()
        material.add_tests(hidden)
        files = manifest(start)
        tests = manifest(hidden)
        locks = {name: digest for name, digest in files.items() if Path(name).name in LOCKS}
    baseline: dict[str, Any] = {"files": len(files), "snapshot": sha256(canonical(files))}
    if task.source:
        parent = f"{task.source.commit}^"
        revisions = git(material.clone, "rev-parse", parent, f"{parent}^{{tree}}")
        commit, tree = revisions.decode().split()
        baseline |= {"repository": task.source.repository, "commit": commit, "tree": tree}
    said = told(task)
    said["environment"]["locks"] = locks
    return Specification(**said, hidden_tests=tests, baseline=baseline)


LOCKS = ("package-lock.json", "uv.lock", "Cargo.lock", "poetry.lock", "pnpm-lock.yaml")


def path_of(folder: Path, version: int) -> Path:
    return folder / FOLDER / f"v{version}.json"


def load(folder: Path, version: int) -> Frozen:
    file = path_of(folder, version)
    if not file.is_file():
        raise ValueError(
            f"version {version} of {folder.name} was never frozen; "
            "`router-bench freeze` does that before anything is run"
        )
    return Frozen.model_validate_json(file.read_text("utf-8"))


def versions(folder: Path) -> list[Frozen]:
    files = (folder / FOLDER).glob("v*.json")
    return sorted(
        (Frozen.model_validate_json(f.read_text("utf-8")) for f in files), key=lambda f: f.version
    )


def freeze(folder: Path, suite: Suite, sources: Path | None, note: str = "") -> Path:
    """Stores the current version. What is stored is never replaced."""
    tasks = [specify(task, folder, sources) for task in suite.tasks]
    earlier = versions(folder)
    for spec in tasks:
        for old in (o for frozen in earlier for o in frozen.tasks if o.task == spec.task):
            if old.version == spec.version and old.fingerprint != spec.fingerprint:
                differs = [k for k, v in old.model_dump().items() if v != spec.model_dump()[k]]
                raise ValueError(
                    f"{spec.task} differs from its version {spec.version} in "
                    f"{', '.join(differs)}; raise the version of the task"
                )
            if old.version > spec.version:
                raise ValueError(f"{spec.task} had version {old.version} already")
    fingerprints = {spec.task: spec.fingerprint for spec in tasks}
    frozen = Frozen(
        suite=folder.name, version=suite.version, note=note, tasks=tasks,
        fingerprints=fingerprints, fingerprint=suite_fingerprint(fingerprints),
    )  # fmt: skip
    file = path_of(folder, suite.version)
    if file.exists():
        if load(folder, suite.version).fingerprint == frozen.fingerprint:
            return file
        raise ValueError(
            f"version {suite.version} of {folder.name} is frozen and differs; "
            "raise the version of the suite"
        )
    if earlier and earlier[-1].version > suite.version:
        raise ValueError(f"{folder.name} had version {earlier[-1].version} already")
    file.parent.mkdir(exist_ok=True)
    file.write_text(frozen.model_dump_json(indent=1) + "\n", "utf-8", newline="\n")
    return file


def differences(task: Task, frozen: Frozen, spec: Specification | None = None) -> list[str]:
    """Where a task is not what was frozen. Without `spec`, which needs the sources,
    only what the suite says can be compared."""
    stored = next((s for s in frozen.tasks if s.task == task.name), None)
    if stored is None:
        return [f"{task.name} is not part of version {frozen.version}"]
    if spec is not None:
        now, was = spec.model_dump(), stored.model_dump()
    else:
        now, was = told(task), stored.model_dump()
        was["environment"] = {k: v for k, v in was["environment"].items() if k != "locks"}
    return [
        f"{task.name}: {name} is not what version {stored.version} says"
        for name, value in now.items()
        if value != was[name]
    ]
