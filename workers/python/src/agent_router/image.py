"""The image that isolated agents run in: tools and packages, and nothing of a task."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from . import isolation
from .specification import LOCKS, Specification, canonical, manifest, sha256
from .suite import Material

WORKERS = Path(__file__).resolve().parents[3]
RECIPE = f"{isolation.LABEL}.recipe"
PACKAGES = f"{isolation.LABEL}.locks"
SDKS = {"codex": "@openai/codex-sdk"}
"""Packages of the agents that can run in there. Programs of others are not downloaded."""

GB = 1024**3
FIRST, FURTHER = 1.9 * GB, 0.5 * GB
"""What a build needs at most while it runs, for the first image and for one that differs
in the project's packages only. See docs/isolation.md for how this adds up."""
RESERVE = 1.0 * GB
"""What has to stay free: a full system drive harms more than a benchmark."""


def worker_packages() -> tuple[dict, dict]:
    """The worker's own package and lock file, reduced to what is needed there. All that
    stays has the versions and checksums of the original."""
    package = json.loads((WORKERS / "node" / "package.json").read_text("utf-8"))
    lock = json.loads((WORKERS / "node" / "package-lock.json").read_text("utf-8"))
    wanted = {n: v for n, v in package["dependencies"].items() if n in SDKS.values()}
    package = {k: v for k, v in package.items() if k != "devDependencies"}
    package["dependencies"] = wanted
    every = lock["packages"]
    root = {k: v for k, v in every[""].items() if k != "devDependencies"} | {"dependencies": wanted}
    kept, open_ends = {"": root}, [("", name) for name in wanted]
    while open_ends:
        place, name = open_ends.pop()
        # Where Node looks: beside the package that asks, then further out.
        while (found := f"{place}/node_modules/{name}".lstrip("/")) not in every and place:
            place = place.rpartition("node_modules/")[0].rstrip("/")
        if found not in every or found in kept:
            continue
        kept[found] = every[found]
        for kind in ("dependencies", "optionalDependencies", "peerDependencies"):
            open_ends += [(found, inner) for inner in every[found].get(kind, {})]
    lock["packages"] = {name: every[name] if name else root for name in every if name in kept}
    return package, lock


def recipe() -> str:
    """Identifies what an image is made of besides the packages of the project."""
    dockerfile = WORKERS / "isolation" / "Dockerfile"
    parts = {
        "Dockerfile": sha256(dockerfile.read_bytes().replace(b"\r\n", b"\n")),
        "src": manifest(WORKERS / "node" / "src"),
        "packages": worker_packages(),
    }
    return sha256(canonical(parts))[:16]


def locks(spec: Specification) -> str:
    return sha256(canonical(spec.environment.get("locks", {})))[:16]


def name(spec: Specification) -> str:
    return f"{isolation.LABEL}:{locks(spec)}"


def find(spec: Specification) -> str:
    """The id of the image for a task. Raises an error if it is not the right one."""
    shown = isolation.docker("image", "inspect", name(spec))
    if shown.returncode != 0:
        if "No such image" not in shown.stderr:
            raise LookupError(f"Docker does not answer: {shown.stderr.strip()[-200:]}")
        raise LookupError(f"there is no image {name(spec)}; run `router-bench image`")
    image = json.loads(shown.stdout)[0]
    labels = image["Config"].get("Labels") or {}
    if labels.get(PACKAGES) != locks(spec):
        raise LookupError("the image was built for other packages than the task states")
    if labels.get(RECIPE) != recipe():
        raise LookupError("the image is older than the worker in this repository")
    return image["Id"]


def any_image() -> str:
    """One that fits this repository, whatever its project. Signing in needs no more."""
    label = f"label={RECIPE}={recipe()}"
    shown = isolation.must(isolation.docker("image", "ls", "--quiet", "--filter", label))
    if not shown:
        raise LookupError("there is no image of this version yet; run `router-bench image` first")
    return shown.split()[0]


def storage() -> Path:
    """A directory on the drive where Docker keeps its images."""
    if sys.platform != "win32":
        root = Path(isolation.must(isolation.docker("info", "--format", "{{.DockerRootDir}}")))
        # With Docker Desktop that is a path in its virtual machine.
        return root if root.exists() else Path.home()
    settings = Path(os.environ.get("APPDATA", "")) / "Docker" / "settings-store.json"
    chosen = ""
    if settings.is_file():
        chosen = json.loads(settings.read_text("utf-8")).get("CustomWslDistroDir") or ""
    local = Path(os.environ.get("LOCALAPPDATA", Path.home()))
    return Path(chosen) if chosen and Path(chosen).exists() else local


def room(first: bool) -> tuple[bool, str]:
    """Whether there is enough space, and what was found."""
    place = storage()
    free = shutil.disk_usage(place).free
    needed = (FIRST if first else FURTHER) + RESERVE
    said = f"{free / GB:.1f} GB free on {place.anchor}, {needed / GB:.1f} GB needed"
    return free >= needed, said


def write_context(context: Path, spec: Specification, material: Material) -> None:
    """Everything that a build sees. Of the project only its lock files."""
    shutil.copytree(WORKERS / "node" / "src", context / "worker" / "src")
    for file, content in zip(("package.json", "package-lock.json"), worker_packages(), strict=True):
        (context / "worker" / file).write_text(json.dumps(content, indent=2), "utf-8")
    shutil.copy(WORKERS / "isolation" / "Dockerfile", context)
    (context / "project").mkdir()
    start = context.with_name("start")
    material.start(start)
    for file in ("package.json", *LOCKS):
        if (start / file).is_file():
            shutil.copy(start / file, context / "project")


def build(spec: Specification, material: Material) -> str:
    """Downloads a system, tools and packages, and shows how it goes."""
    first = not isolation.docker("image", "ls", "--quiet", "--filter", f"label={RECIPE}").stdout
    enough, said = room(first)
    if not enough:
        raise RuntimeError(f"not enough space: {said}")
    with tempfile.TemporaryDirectory(prefix="router-image-") as temp:
        context = Path(temp) / "context"
        write_context(context, spec, material)
        command = [
            "docker", "build", "--tag", name(spec), "--label", f"{RECIPE}={recipe()}",
            "--label", f"{PACKAGES}={locks(spec)}", str(context),
        ]  # fmt: skip
        if subprocess.run(command, stdin=subprocess.DEVNULL, timeout=3600).returncode != 0:
            raise RuntimeError("the image could not be built; Docker says why above")
    return name(spec)


def account_command(agent: str, image: str, command: list[str]) -> list[str]:
    """Lets the agent's own program sign itself in or out, in a volume of its own. The
    sign-in of the same agent on this computer is neither read nor copied. This container
    has a network, because the agent has to reach its service, and nothing of a task."""
    provider = isolation.PROVIDERS[agent]
    env = [f"--env={k}={'/login' if v == '/state' else v}" for k, v in provider.env.items()]
    settings = [
        option
        for text in provider.settings.values()
        for line in text.splitlines()
        for option in ("-c", line.replace(" = ", "=", 1))
    ]
    return [
        "docker", "run", "--rm", "--interactive", "--tty", "--user=0:0", "--network=bridge",
        *isolation.RESTRICTIONS, isolation.mounted(isolation.volume(agent), "/login", True), *env,
        f"--entrypoint={command[0]}", image, *command[1:], *settings,
    ]  # fmt: skip
