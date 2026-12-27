"""The image that isolated agents run in: tools and packages, and nothing of a task."""

import json
import shutil
import tempfile
from pathlib import Path

from . import isolation
from .specification import LOCKS, Specification, canonical, manifest, sha256
from .suite import Material

WORKERS = Path(__file__).resolve().parents[3]
RECIPE = f"{isolation.LABEL}.recipe"
PACKAGES = f"{isolation.LABEL}.locks"


def recipe() -> str:
    """Identifies what an image is made of besides the packages of the project."""
    dockerfile = WORKERS / "isolation" / "Dockerfile"
    parts = {
        "Dockerfile": sha256(dockerfile.read_bytes().replace(b"\r\n", b"\n")),
        "worker": manifest(WORKERS / "node", leave_out=("node_modules", "test")),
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
        raise LookupError(f"there is no image {name(spec)}; run `router-bench image`")
    image = json.loads(shown.stdout)[0]
    labels = image["Config"].get("Labels") or {}
    if labels.get(PACKAGES) != locks(spec):
        raise LookupError("the image was built for other packages than the task states")
    if labels.get(RECIPE) != recipe():
        raise LookupError("the image is older than the worker in this repository")
    return image["Id"]


def build(spec: Specification, material: Material) -> str:
    """Downloads a system, tools and packages. Only lock files of the project are sent."""
    with tempfile.TemporaryDirectory(prefix="router-image-") as temp:
        context, start = Path(temp) / "context", Path(temp) / "start"
        shutil.copytree(WORKERS / "node" / "src", context / "worker" / "src")
        for file in ("package.json", "package-lock.json"):
            shutil.copy(WORKERS / "node" / file, context / "worker")
        shutil.copy(WORKERS / "isolation" / "Dockerfile", context)
        (context / "project").mkdir()
        material.start(start)
        for file in ("package.json", *LOCKS):
            if (start / file).is_file():
                shutil.copy(start / file, context / "project")
        command = [
            "build", "--tag", name(spec), "--label", f"{RECIPE}={recipe()}",
            "--label", f"{PACKAGES}={locks(spec)}", str(context),
        ]  # fmt: skip
        isolation.must(isolation.docker(*command, timeout=3600))
    return name(spec)


def login_command(agent: str, image: str) -> list[str]:
    """Signs an agent in by itself, in a volume of its own. The sign-in of the same agent
    on this computer is neither read nor copied."""
    provider = isolation.PROVIDERS[agent]
    env = [f"--env={k}={'/login' if v == '/state' else v}" for k, v in provider.env.items()]
    return [
        "docker", "run", "--rm", "--interactive", "--tty", "--pull=never",
        "--security-opt=no-new-privileges", "--cap-drop=ALL",
        f"--mount=type=volume,src={isolation.volume(agent)},dst=/login", *env,
        f"--entrypoint={provider.sign_in[0]}", image, *provider.sign_in[1:],
    ]  # fmt: skip
