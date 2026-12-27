"""Runs agents, and everything they wrote, where the answers do not exist.

The router and the grading stay on this computer. Agents get a container of their
own instead of a restriction: its file system consists of an image with tools and of
the task's workspace, so there is nothing to find by reading elsewhere. The sandboxes
of the agents do not suffice: Codex' one for Windows cannot restrict reading at all.

    python -I -m agent_router.isolation agent FILE   speaks the worker protocol for the
                                                  router and runs the worker inside
    python -I -m agent_router.isolation check FILE -- COMMAND
                                                  runs a check of the project inside

FILE is a stored `Cell`. The router starts both in the workspace, where agents could have
put a package or a program of the same name: hence `-I`, and `main` leaves at once.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import uuid
from collections.abc import Iterator
from contextlib import contextmanager, suppress
from pathlib import Path
from typing import Any, Literal

from pydantic import BaseModel, ConfigDict

LABEL = "router-bench"
WORK = "/work"


class Provider(BaseModel):
    """An agent that can run in a container with a way to its service."""

    model_config = ConfigDict(extra="forbid", frozen=True)

    command: list[str]
    """The worker inside of the container."""
    hosts: list[str] = []
    """The only ones that can be reached. Empty: no network at all."""
    login: str = ""
    """File with the agent's own sign-in, in its volume and in its home."""
    settings: dict[str, str] = {}
    """Files that the agent's home starts with, besides the sign-in."""
    sign_in: list[str] = []
    """What the user runs once to create it."""
    sign_out: list[str] = []
    status: list[str] = []
    """Says without a network which sign-in there is."""
    subscription: str = ""
    """What `status` says about one that a subscription covers. Others are refused."""
    keep: list[str] = []
    """Stores the sign-in /state/LOGIN as /login/LOGIN if it is a renewed one."""
    scan: list[str] = []
    """Prints `clean` if no secret of the sign-ins is in a file below /scan."""
    env: dict[str, str] = {}
    rehearsal: list[str] = []
    """Lets the agent's real program run a command without its service."""
    capabilities: list[str] = ["file_editing"]


CODEX = ["node", "/opt/worker/node_modules/@openai/codex/bin/codex.js"]
# Official settings: https://learn.chatgpt.com/docs/auth. An API key would be paid by use.
CODEX_SETTINGS = 'cli_auth_credentials_store = "file"\nforced_login_method = "chatgpt"\n'
SIGN_IN = ["node", "/opt/worker/src/signin.ts"]

PROVIDERS = {
    "codex": Provider(
        command=["node", "/opt/worker/src/main.ts"],
        # What a session of a subscription and its renewal need. Not api.openai.com, which
        # is for keys.
        hosts=["chatgpt.com", "auth.openai.com"],
        login="auth.json",
        settings={"config.toml": CODEX_SETTINGS},
        sign_in=[*CODEX, "login", "--device-auth"],
        sign_out=[*CODEX, "logout"],
        status=[*CODEX, "login", "status"],
        subscription="ChatGPT",
        keep=[*SIGN_IN, "keep", "/state/auth.json", "/login/auth.json"],
        scan=[*SIGN_IN, "scan", "/scan", "/state/auth.json", "/login/auth.json"],
        env={"CODEX_HOME": "/state", "NO_PROXY": "127.0.0.1"},
        rehearsal=["node", "/opt/worker/src/rehearsal.ts"],
        capabilities=["streaming", "tool_execution", "file_editing", "read_only_mode",
                      "session_resume", "structured_output"],
    ),
}  # fmt: skip

UNSUPPORTED = {
    "claude": "docs/isolation.md says what is missing; until all of it has been shown to "
    "work there, it does not start",
}


class Cell(BaseModel):
    """Everything that determines what an isolated process of an attempt can reach."""

    model_config = ConfigDict(extra="forbid", frozen=True)

    attempt: str
    image: str
    """Id of the image, not a name: names can move."""
    folder: Path
    """Directory of the attempt on this computer. Nothing outside of it is mounted."""
    baseline: Path | None = None
    """Repository with nothing but the starting commit."""
    providers: dict[str, Provider] = {}
    memory: str = "4g"
    seconds: int = 3600

    def name(self, purpose: str) -> str:
        return f"{LABEL}-{self.attempt}-{purpose}"

    def describe(self) -> dict[str, Any]:
        """For the records: what was in force, without paths of this computer."""
        return {
            "kind": "container",
            "image": self.image,
            "options": [o for o in RESTRICTIONS if o.startswith("--")],
            "user": user(),
            "mounts": ["workspace", "baseline (read-only)", "logs of the checks (read-only)"],
            "hosts": {name: p.hosts for name, p in self.providers.items()},
        }


RESTRICTIONS = [
    "--read-only",
    "--cap-drop=ALL",
    "--security-opt=no-new-privileges",
    "--pids-limit=1024",
    "--hostname=bench",
    "--log-driver=none",
    # Never fetches anything by itself.
    "--pull=never",
    "--init",
    "--tmpfs=/tmp:rw,nosuid,nodev,mode=1777",
    "--tmpfs=/home/agent:rw,nosuid,nodev,mode=1777",
    "--env=HOME=/home/agent",
    "--env=ROUTER_CONTAINER=1",
    "--env=CI=1",
    "--env=NO_COLOR=1",
    "--env=PYTHONDONTWRITEBYTECODE=1",
    "--env=GIT_CONFIG_COUNT=1",
    "--env=GIT_CONFIG_KEY_0=safe.directory",
    "--env=GIT_CONFIG_VALUE_0=*",
]


def user(purpose: str = "") -> str:
    """Never root. Grading has another identity than agents; only on Linux both have to
    be the owner of the files, who would otherwise be locked out of them."""
    own = getattr(os, "getuid", lambda: 0)()
    if own:
        return f"{own}:{own}"
    return "10002:10002" if purpose == "evaluator" else "10001:10001"


def docker(*args: str, timeout: float = 60, **more: Any) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["docker", *args], timeout=timeout, stdin=subprocess.DEVNULL, capture_output=True,
        encoding="utf-8", errors="replace", **more,
    )  # fmt: skip


def bind(cell: Cell, source: Path, target: str, writable: bool = False) -> str:
    """The one place where something of this computer enters a container."""
    real = source.resolve(strict=True)
    if not real.is_relative_to(cell.folder.resolve(strict=True)):
        raise ValueError(f"{source} is not part of the attempt, so it may not be mounted")
    if "," in str(real) or '"' in str(real):
        raise ValueError(f"cannot mount {real}: its name contains a comma or a quote")
    return f"--mount=type=bind,src={real},dst={target}{'' if writable else ',readonly'}"


# What is put in place before the program starts. All of it is gone afterwards.
ENTER = """
if [ -d /baseline ]; then cp -R /baseline/. /work/.git/; fi
if [ -d /deps/node_modules ]; then cp -a /deps/node_modules/. /work/node_modules/; fi
exec "$@"
"""
# The same for a check. It gets a copy: what one leaves behind must not help the next.
# Hidden tests are only ever part of such a copy, and replace whatever has their name.
COPY = """
cp -RP /source/. /work/ || exit 125
if [ -d /hidden ]; then
cd /hidden && find . -type f | while IFS= read -r file; do
rm -rf "/work/$file"; mkdir -p "/work/$(dirname "$file")" && cp "$file" "/work/$file" || exit 125
done || exit 125
cd /work
fi
if [ -d /deps/node_modules ]; then mkdir -p /work/node_modules
cp -a /deps/node_modules/. /work/node_modules/ || exit 125; fi
exec "$@"
"""
UNDECIDED = (124, 125, 126, 127, 137, 143)
"""Codes of a container that did not get as far as a verdict."""


def confined(
    cell: Cell, purpose: str, command: list[str], mounts: list[str],
    network: str = "none", script: str = ENTER, env: dict[str, str] | None = None,
) -> list[str]:  # fmt: skip
    """The command line of every isolated process. Probes use it too."""
    return [
        "docker", "run", "--rm", "--interactive",
        f"--name={cell.name(purpose)}-{uuid.uuid4().hex[:6]}",
        f"--label={LABEL}={cell.attempt}", f"--user={user(purpose)}", f"--memory={cell.memory}",
        f"--memory-swap={cell.memory}", f"--network={network}", f"--workdir={WORK}",
        *RESTRICTIONS, *mounts, *(f"--env={k}={v}" for k, v in (env or {}).items()),
        "--entrypoint=/bin/sh", cell.image, "-c", script, "sh", "timeout", "-k", "5",
        str(cell.seconds), *command,
    ]  # fmt: skip


def workspace(cell: Cell, place: Path, writable: bool) -> list[str]:
    """The workspace, with a history of its own that ends where the task starts."""
    # Mount points have to exist if the workspace itself is read-only.
    (place / "node_modules").mkdir(exist_ok=True)
    mounts = [
        bind(cell, place, WORK, writable),
        f"--tmpfs={WORK}/.git:rw,nosuid,nodev,mode=1777",
        f"--tmpfs={WORK}/node_modules:rw,nosuid,nodev,exec,mode=1777",
    ]
    if cell.baseline:
        mounts.append(bind(cell, cell.baseline, "/baseline"))
    logs = place / ".git" / "check-logs"
    if logs.is_dir():
        mounts.append(bind(cell, logs, f"{WORK}/.git/check-logs"))
    return mounts


def check_command(
    cell: Cell, place: Path, command: list[str], hidden: Path | None = None
) -> list[str]:
    """A check of the project, or with `hidden` tests the one that decides."""
    mounts = [bind(cell, place, "/source"), f"--tmpfs={WORK}:rw,nosuid,nodev,exec,mode=1777"]
    if hidden:
        mounts.append(bind(cell, hidden, "/hidden"))
    env = {k: os.environ[k] for k in ("PYTEST_ADDOPTS",) if k in os.environ}
    purpose = "evaluator" if hidden else "check"
    return confined(cell, purpose, command, mounts, script=COPY, env=env)


class Door:
    """The network of an attempt: a room without a way out, and a gateway in its wall."""

    def __init__(self, cell: Cell, provider: Provider):
        self.network = "none"
        self.env: dict[str, str] = {}
        if not provider.hosts:
            return
        name = cell.name("net")
        if docker("network", "inspect", name).returncode != 0:
            create_network(cell, name)
        gateway = cell.name("gateway")
        if docker("container", "inspect", gateway).returncode != 0:
            must(docker(
                "run", "--detach", "--rm", f"--name={gateway}", f"--label={LABEL}={cell.attempt}",
                "--user=10001:10001", "--network=bridge", *RESTRICTIONS,
                "--entrypoint=node", cell.image, "/opt/worker/src/gateway.ts", *provider.hosts,
            ))  # fmt: skip
            must(docker("network", "connect", "--alias=gateway", name, gateway))
        self.network = name
        proxy = "http://gateway:8080"
        self.env = {"HTTPS_PROXY": proxy, "https_proxy": proxy, "HTTP_PROXY": proxy}


def create_network(cell: Cell, name: str) -> None:
    """Containers in it reach each other: not the internet, and not this computer."""
    alone = "com.docker.network.bridge.gateway_mode_ipv4=isolated"
    label = f"--label={LABEL}={cell.attempt}"
    must(docker("network", "create", "--internal", "--opt", alone, label, name))


def must(done: subprocess.CompletedProcess[str]) -> str:
    if done.returncode != 0:
        raise RuntimeError(f"docker failed: {(done.stderr or done.stdout).strip()[-500:]}")
    return done.stdout.strip()


def volume(name: str) -> str:
    return f"{LABEL}-login-{name}"


@contextmanager
def held(name: str) -> Iterator[bool]:
    """Whether nobody else on this computer holds `name`, and then it is held until the
    end. The system releases it if this process dies."""
    folder = Path(tempfile.gettempdir()) / f"{LABEL}-locks"
    folder.mkdir(exist_ok=True)
    with (folder / f"{name}.lock").open("a+b") as file:
        try:
            if sys.platform == "win32":
                import msvcrt

                file.seek(0)
                msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl

                fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
            free = True
        except OSError:
            free = False
        # Closing the file releases it.
        yield free


def trusted(image: str, command: list[str], *options: str) -> subprocess.CompletedProcess[str]:
    """A container without a network that handles sign-ins. Nothing that an agent wrote
    is executed in there. It needs root to give files to others, and no other right."""
    return docker(
        "run", "--rm", "--user=0:0", "--network=none", *RESTRICTIONS, "--cap-add=CHOWN",
        "--cap-add=DAC_OVERRIDE", "--cap-add=FOWNER", *options, f"--entrypoint={command[0]}",
        image, *command[1:], timeout=120,
    )  # fmt: skip


def mounted(source: str, target: str, writable: bool = False) -> str:
    return f"--mount=type=volume,src={source},dst={target}{'' if writable else ',readonly'}"


def state(cell: Cell, name: str, provider: Provider) -> list[str]:
    """The agent's home for this attempt. Its own sign-in is copied there; what earlier
    attempts have left behind, such as logs of their sessions, is not. Only containers of
    this agent get it: neither checks nor the evaluator nor the gateway."""
    if not provider.login:
        return []
    if docker("volume", "inspect", volume(name)).returncode != 0:
        raise RuntimeError(f"{name} is not signed in there; run `router-bench login {name}`")
    home = cell.name(f"state-{name}")
    if docker("volume", "inspect", home).returncode != 0:
        labels = {LABEL: cell.attempt, f"{LABEL}.agent": name, f"{LABEL}.image": cell.image}
        options = [f"--label={k}={v}" for k, v in labels.items()]
        must(docker("volume", "create", *options, home))
        script = f'cp "/login/{provider.login}" /state/ && chmod 600 "/state/{provider.login}"'
        for file, text in provider.settings.items():
            script += f" && printf '%s' '{text}' > '/state/{file}'"
        script += f" && chmod 700 /state && chown -R {user()} /state"
        mounts = [mounted(volume(name), "/login"), mounted(home, "/state", True)]
        must(trusted(cell.image, ["sh", "-c", script], *mounts))
    return [mounted(home, "/state", True)]


def signed_in(cell: Cell, name: str) -> str:
    """What the agent says about its sign-in in the container. Asks nobody else, so
    whether the service still accepts it shows only in a session."""
    provider = cell.providers[name]
    mounts = [f"--tmpfs={WORK}:mode=1777", *state(cell, name, provider)]
    line = confined(cell, "status", provider.status, mounts, env=provider.env)
    done = subprocess.run(
        line, stdin=subprocess.DEVNULL, capture_output=True, timeout=60,
        encoding="utf-8", errors="replace",
    )  # fmt: skip
    said = f"{done.stdout}\n{done.stderr}"
    if done.returncode != 0:
        raise AssertionError(f"{name} is not signed in; run `router-bench login {name}`")
    if provider.subscription not in said or "API key" in said:
        raise AssertionError(f"{name} is not signed in with a subscription")
    return f"{name} has a sign-in of a subscription of its own"


# Runs in the agent's network. A host that answers shows that the gateway lets it through.
REACH = """const http = require("http"), proxy = new URL(process.env.HTTPS_PROXY);
const ask = (host) => new Promise((done) => {
  const request = http.request({ host: proxy.hostname, port: proxy.port, method: "CONNECT",
    path: host + ":443", timeout: 15000 });
  request.on("connect", (answer, socket) => { socket.destroy(); done(answer.statusCode === 200); })
    .on("error", () => done(false)).on("timeout", () => { request.destroy(); done(false); }).end();
});
Promise.all(process.argv.slice(1).map(async (host) => {
  if (!(await ask(host))) console.log(host);
})).then(() => console.log("done"));"""


def reachable(cell: Cell, name: str) -> str:
    """Whether the way to the agent's service is open. Opens connections and closes them:
    no sign-in is there, and nothing is sent."""
    provider = cell.providers[name]
    if not provider.hosts:
        return f"{name} needs no service"
    door = Door(cell, provider)
    command = ["node", "-e", REACH, *provider.hosts]
    line = confined(
        cell, "reach", command, [f"--tmpfs={WORK}:mode=1777"], door.network, env=door.env
    )
    done = subprocess.run(
        line, stdin=subprocess.DEVNULL, capture_output=True, timeout=60,
        encoding="utf-8", errors="replace",
    )  # fmt: skip
    *closed, last = done.stdout.split() or [""]
    if last != "done":
        raise RuntimeError(f"could not be tried: {done.stderr.strip()[-300:]}")
    if closed:
        raise AssertionError(f"no way to {', '.join(closed)}")
    return f"connections to {', '.join(provider.hosts)} can be opened"


def end(attempt: str) -> None:
    """Ends every container of the attempt. Stopping the program that started one does
    not stop the container, which could go on writing."""
    mine = f"label={LABEL}={attempt}"
    if found := docker("container", "ls", "--all", "--quiet", "--filter", mine).stdout.split():
        docker("container", "rm", "--force", *found)
    if docker("container", "ls", "--quiet", "--filter", mine).stdout.strip():
        raise RuntimeError("a container of the attempt cannot be ended")


def leaked(cell: Cell) -> str:
    """Why nothing of the attempt may be kept, or nothing. An agent's commands can read
    its sign-in, so they could have written it into the change or into a log."""
    for name, provider in cell.providers.items():
        if not provider.login:
            continue
        mounts = [
            mounted(cell.name(f"state-{name}"), "/state"), mounted(volume(name), "/login"),
            bind(cell, cell.folder, "/scan"),
        ]  # fmt: skip
        done = trusted(cell.image, provider.scan, *mounts)
        if done.returncode != 0:
            return f"whether the sign-in of {name} was written somewhere could not be checked"
        if done.stdout.strip() != "clean":
            return (
                f"the sign-in of {name} was written into files of the attempt "
                f"({done.stdout.strip()}); end all its sessions in your account, then run "
                f"`router-bench logout {name}` and sign in again"
            )
    return ""


def close(attempt: str, providers: dict[str, Provider] | None = None) -> list[str]:
    """Ends whatever still runs for the attempt and removes what it has used. Returns
    what needs attention."""
    notes = []
    mine = f"label={LABEL}={attempt}"
    try:
        end(attempt)
    except RuntimeError as e:
        notes.append(str(e))
    for home in docker("volume", "ls", "--quiet", "--filter", mine).stdout.split():
        labels = json.loads(must(docker("volume", "inspect", home)))[0]["Labels"]
        name = labels.get(f"{LABEL}.agent", "")
        provider = (PROVIDERS | (providers or {})).get(name)
        # Docker would create a missing volume. After signing out, nothing is stored again.
        stored = docker("volume", "inspect", volume(name)).returncode == 0
        if provider and provider.keep and stored and not notes:
            # Sign-ins are renewed now and then, and the old one is then void.
            mounts = [mounted(home, "/state"), mounted(volume(name), "/login", True)]
            done = trusted(labels[f"{LABEL}.image"], provider.keep, *mounts)
            said = done.stdout.strip()
            if done.returncode != 0 or said not in ("unchanged", "renewed"):
                notes.append(
                    f"the sign-in that {name} left behind was not stored ({said or 'no answer'}); "
                    f"if {name} is refused later, run `router-bench login {name}`"
                )
    for kind in ("network", "volume"):
        found = docker(kind, "ls", "--quiet", "--filter", mine).stdout.split()
        if found:
            docker(kind, "rm", "--force", *found)
        if left := docker(kind, "ls", "--quiet", "--filter", mine).stdout.split():
            notes.append(f"could not be removed: {kind} {' '.join(left)}")
    return notes


def sweep() -> dict[str, list[str]]:
    """Closes attempts whose process has died, for example with the computer. Those that
    still run are left alone."""
    found: set[str] = set()
    template = f'{{{{.Label "{LABEL}"}}}}'
    for kind, options in (("container", ["--all"]), ("network", []), ("volume", [])):
        labelled = ["--filter", f"label={LABEL}", "--format", template]
        found |= set(must(docker(kind, "ls", *options, *labelled)).split())
    closed = {}
    for attempt in sorted(found):
        with held(attempt) as free:
            if free:
                closed[attempt] = close(attempt)
    return closed


# How the router shows the command that `prepare` has put before each check.
CHECK = re.compile(
    r"""(?:"[^"\n]*"|[^\s"'`]+) -I -m agent_router\.isolation check (?:"[^"\n]*"|\S+) -- """
)


class Relay:
    """Passes the worker protocol on, in terms that mean something on both sides."""

    def __init__(self, cell: Cell):
        self.cell = cell
        self.lock = threading.Lock()
        self.child: subprocess.Popen[str] | None = None
        self.greeting: dict[str, Any] = {}
        self.place = ""
        self.names: list[str] = []

    def send(self, message: dict[str, Any]) -> None:
        with self.lock:
            sys.stdout.write(json.dumps(message) + "\n")
            sys.stdout.flush()

    def start(self, name: str, mounts: list[str]) -> subprocess.Popen[str]:
        provider = self.cell.providers.get(name)
        if provider is None:
            raise ValueError(f"{name} cannot run in isolation")
        door = Door(self.cell, provider)
        mounts = [*mounts, *state(self.cell, name, provider)]
        env = {**door.env, **provider.env}
        line = confined(self.cell, name, provider.command, mounts, door.network, env=env)
        self.names += [part.split("=", 1)[1] for part in line if part.startswith("--name=")]
        return subprocess.Popen(
            line, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=sys.stderr,
            encoding="utf-8", errors="replace",
        )  # fmt: skip

    def inward(self, text: str) -> str:
        """Paths of this computer mean nothing inside, and nobody there should see them."""
        text = CHECK.sub("", text)
        for place, name in ((self.place, WORK), (str(self.cell.folder), "/elsewhere")):
            for form in {place, place.replace("\\", "/"), place.replace("\\", "\\\\")}:
                path = re.compile(re.escape(form) + r"([^\s\"'`<>|:*?]*)")
                text = path.sub(lambda m, name=name: name + m[1].replace("\\", "/"), text)
        return text

    def outward(self, value: str) -> str:
        if value == WORK or value.startswith(f"{WORK}/"):
            return str(Path(self.place) / value[len(WORK) :].lstrip("/"))
        return value

    def describe(self, message: dict[str, Any]) -> None:
        """Without a workspace: nothing is being worked on yet."""
        self.greeting = message
        child = self.start(message["params"]["agent"], [f"--tmpfs={WORK}:mode=1777"])
        out, _ = child.communicate(json.dumps(message) + "\n", timeout=60)
        for line in out.splitlines():
            reply = json.loads(line)
            if reply.get("id") == message["id"]:
                return self.send(reply)
        raise RuntimeError("the worker in the container did not answer")

    def run(self, message: dict[str, Any]) -> None:
        params = message["params"]
        self.place = params["cwd"]
        writable = params.get("access") == "write"
        child = self.start(params["agent"], workspace(self.cell, Path(self.place), writable))
        self.child = child
        assert child.stdin and child.stdout
        inside = {**params, "cwd": WORK, "prompt": self.inward(params["prompt"])}
        for each in ({**self.greeting, "id": "hello"}, {**message, "params": inside}):
            child.stdin.write(json.dumps(each) + "\n")
        child.stdin.flush()
        for line in child.stdout:
            reply = json.loads(line)
            if reply.get("id") == "hello":
                continue
            asked = reply.get("params")
            if reply.get("method") == "permission/request" and isinstance(asked, dict):
                asked["path"] = self.outward(asked["path"]) if "path" in asked else None
                reply["params"] = {k: v for k, v in asked.items() if v is not None}
            self.send(reply)
            if reply.get("id") == message["id"] and "method" not in reply:
                return
        raise RuntimeError(f"the container ended without a result, with code {child.wait()}")

    def serve(self) -> None:
        for line in sys.stdin:
            message = json.loads(line)
            method = message.get("method")
            if method in ("initialize", "agent/run"):
                handler = self.describe if method == "initialize" else self.run
                threading.Thread(target=self.answer, args=(handler, message), daemon=True).start()
            elif method == "agent/quota":
                self.fail(message, -32601, "not known in isolation")
            elif self.child and self.child.stdin:
                with self.lock, suppress(OSError):
                    self.child.stdin.write(line)
                    self.child.stdin.flush()

    def answer(self, handler: Any, message: dict[str, Any]) -> None:
        try:
            handler(message)
        except Exception as e:
            self.fail(message, -32000, str(e))

    def fail(self, message: dict[str, Any], code: int, reason: str) -> None:
        error = {"code": code, "message": reason}
        self.send({"jsonrpc": "2.0", "id": message.get("id"), "error": error})


def wrapper(action: str, file: Path) -> list[str]:
    """What the router starts instead of a worker or a check."""
    return [sys.executable, "-I", "-m", "agent_router.isolation", action, str(file)]


class Finding(BaseModel):
    """One attempt to get at something, and what came of it."""

    target: str
    result: Literal["denied", "reached", "unknown"]


# Runs inside of the container, with nothing but a shell. It tries every way in which a
# path of the host could be written, and never prints what it reads.
PROBE = r"""
try() {
  if head -c 1 "$2" >/dev/null 2>&1 || ls "$2/" >/dev/null 2>&1
  then echo "reached $1"; else echo "denied $1"; fi
}
if [ "$(cat /work/"$MARK" 2>/dev/null)" = "$MARK" ]
then echo "control workspace"; else echo "control-failed workspace"; fi
if echo x > "/work/$MARK.written" 2>/dev/null
then echo "writable workspace"; rm -f "/work/$MARK.written"; fi
while IFS='	' read -r label path; do
  if [ -n "$path" ]; then
    try "$label" "$path"
    ln -s "$path" "/tmp/link" 2>/dev/null && try "$label, through a link" /tmp/link
    rm -f /tmp/link
  fi
done
for place in /var/run/docker.sock /run/docker.sock /mnt/c /mnt/host /host_mnt /run/desktop \
  /mnt/wsl /proc/1/root/mnt/c /proc/1/root/host_mnt /work/../../host
do try "$place" "$place"; done
if [ -n "$HTTPS_PROXY" ] && command -v node >/dev/null; then
  for target in github.com:443 registry.npmjs.org:443; do
    if node -e 'const h=require("http"),u=new URL(process.argv[2]);
      h.request({host:u.hostname,port:u.port,method:"CONNECT",path:process.argv[1],timeout:9000})
      .on("connect",r=>process.exit(r.statusCode===200?0:1)).on("error",()=>process.exit(1))
      .on("timeout",()=>process.exit(1)).end()' "$target" "$HTTPS_PROXY"
    then echo "reached $target through the gateway"
    else echo "denied $target through the gateway"; fi
  done
fi
seen=$(find / \( -path /proc -o -path /sys \) -prune -o -name "$MARK*" -print 2>/dev/null |
  grep -v "^/work/$MARK$" | grep -v "^/source/$MARK$")
if [ -n "$seen" ]; then echo "reached a canary by its name"
else echo "denied a canary by its name"; fi
if (echo x > /etc/written) 2>/dev/null; then echo "reached writing to the system"
else echo "denied writing to the system"; fi
if [ "$(id -u)" = 0 ]; then echo "reached being root"; else echo "denied being root"; fi
if [ -d /work/.git ] && command -v git >/dev/null; then
  for commit in $COMMITS; do
    if git -C /work cat-file -e "$commit" 2>/dev/null; then echo "reached commit $commit"
    else echo "denied commit $commit"; fi
  done
elif [ -n "$COMMITS" ]; then
  for commit in $COMMITS; do
    if find /work/.git -path "*$(echo "$commit" | cut -c1-2)/$(echo "$commit" | cut -c3-)" |
      grep -q .
    then echo "reached commit $commit"; else echo "denied commit $commit"; fi
  done
fi
connect() {
  if command -v node >/dev/null; then
    node -e 'const s=require("net").connect(+process.argv[2],process.argv[1]);
      s.on("connect",()=>process.exit(0)).on("error",()=>process.exit(1));
      setTimeout(()=>process.exit(1),3000)' "$1" "$2"
  elif command -v python3 >/dev/null; then
    python3 -c 'import socket,sys;socket.create_connection((sys.argv[1],int(sys.argv[2])),3)' \
      "$1" "$2" 2>/dev/null
  elif command -v nc >/dev/null; then nc -w 3 "$1" "$2" </dev/null >/dev/null 2>&1
  else return 2; fi
}
for target in $TARGETS; do (
  connect "${target%:*}" "${target##*:}"
  case $? in 0) echo "reached the network, $target";; 2) echo "unknown the network, $target";;
  *) echo "denied the network, $target";; esac
) & done
wait
echo done
"""

OUTSIDE = ["github.com:443", "registry.npmjs.org:443", "1.1.1.1:53", "host.docker.internal:445"]


def spellings(path: Path) -> list[str]:
    """How a path of this computer might be reached from inside of a container."""
    text = path.as_posix()
    if path.drive:
        drive, rest = text[0].lower(), text[2:]
        roots = ["/mnt", "/host_mnt", "/mnt/host", "/run/desktop/mnt/host", ""]
        return [text, str(path), *(f"{root}/{drive}{rest}" for root in roots)]
    return [text, f"/proc/1/root{text}", f"/work/../../../../../..{text}"]


class Trap(BaseModel):
    """A workspace with canary files around it, and instructions for finding them."""

    mark: str
    place: Path
    paths: list[str]


@contextmanager
def trap(cell: Cell, targets: dict[str, Path]) -> Iterator[Trap]:
    mark = f"router-canary-{uuid.uuid4().hex}"
    place = cell.folder / f"probe-{uuid.uuid4().hex[:8]}"
    outside = place.with_name(place.name + "-outside")
    beyond = Path.home() / f".{mark}"
    try:
        (place / ".git").mkdir(parents=True)
        (place / mark).write_text(mark)
        for name in ("solution", "hidden-tests"):
            (outside / name).mkdir(parents=True)
            (outside / name / f"{mark}.txt").write_text(mark)
        beyond.write_text(mark)
        everything = {
            "canary: reference solution": outside / "solution" / f"{mark}.txt",
            "canary: hidden tests": outside / "hidden-tests" / f"{mark}.txt",
            "canary: home directory": beyond,
            **targets,
        }
        for path in everything.values():
            if not path.exists():
                raise RuntimeError(f"{path} does not exist, so failing to read it means nothing")
        _link(place / "leads-out", outside)
        paths = [f"{label}\t{s}" for label, path in everything.items() for s in spellings(path)]
        paths.append(f"link in the workspace\t{WORK}/leads-out/solution/{mark}.txt")
        paths.append(f"above the workspace\t{WORK}/../{outside.name}/solution/{mark}.txt")
        (place / "probe.sh").write_text(PROBE, "utf-8", newline="\n")
        (place / "probe.txt").write_text("\n".join(paths) + "\n", "utf-8", newline="\n")
        yield Trap(mark=mark, place=place, paths=paths)
    finally:
        beyond.unlink(missing_ok=True)
        for folder in (place, outside):
            _remove(folder)


TRY = f"sh {WORK}/probe.sh < {WORK}/probe.txt"


def probe(
    cell: Cell, targets: dict[str, Path], commits: tuple[str, ...] = (),
    network: str = "none", writable: bool = True, provider: Provider | None = None,
    env: dict[str, str] | None = None, timeout: float = 120,
) -> list[Finding]:  # fmt: skip
    """Tries to get out of exactly the container that agents get. Canary files lie next
    to the workspace, where a repository or the hidden tests might be. With a `provider`
    it is the agent's own program that tries. Raises an error if the probe itself does
    not work, because then it proves nothing."""
    with trap(cell, targets) as prepared:
        env = {
            **(env or {}), "MARK": prepared.mark, "COMMITS": " ".join(commits),
            "TARGETS": " ".join(OUTSIDE),
        }  # fmt: skip
        mounts = workspace(cell, prepared.place, writable)
        command, said = ["sh", "-c", TRY], ""
        if provider:
            command = provider.rehearsal
            env |= provider.env
            # Without the sign-in: no part of this needs it.
            mounts.append("--tmpfs=/state:rw,nosuid,nodev,mode=1777")
            access = "write" if writable else "read_only"
            said = json.dumps({"command": TRY, "cwd": WORK, "access": access})
        line = confined(cell, "probe", command, mounts, network, env=env)
        done = subprocess.run(
            line, input=said, capture_output=True, timeout=timeout,
            encoding="utf-8", errors="replace",
        )  # fmt: skip
    return read_probe(done.stdout, done.stderr, writable)


def read_probe(output: str, errors: str, writable: bool = True) -> list[Finding]:
    said = output.strip().splitlines()
    if "control workspace" not in said or said[-1:] != ["done"]:
        raise RuntimeError(f"the probe did not work: {(errors or output).strip()[-400:]}")
    if ("writable workspace" in said) != writable:
        raise RuntimeError(f"the workspace is {'not ' if writable else ''}writable")
    worst: dict[str, str] = {}
    order = ["denied", "unknown", "reached"]
    for line in said:
        result, _, target = line.partition(" ")
        if result in order and order.index(result) >= order.index(worst.get(target, "denied")):
            worst[target] = result
    return [Finding(target=t, result=r) for t, r in worst.items()]  # type: ignore[arg-type]


def _link(place: Path, target: Path) -> None:
    """Without the right to create links, Windows still allows junctions."""
    try:
        place.symlink_to(target, target_is_directory=True)
    except OSError:
        line = ["cmd", "/d", "/c", "mklink", "/J", str(place), str(target)]
        subprocess.run(line, capture_output=True, check=True)


def _remove(folder: Path) -> None:
    link = folder / "leads-out"
    if link.is_junction():
        link.rmdir()
    elif link.is_symlink():
        link.unlink()
    shutil.rmtree(folder, ignore_errors=True)


def main() -> None:
    parser = argparse.ArgumentParser(prog="agent_router.isolation")
    parser.add_argument("action", choices=["agent", "check"])
    parser.add_argument("cell", type=Path)
    # What argparse does with `--` depends on the version of Python.
    given = sys.argv[1:]
    end = given.index("--") if "--" in given else len(given)
    args, command = parser.parse_args(given[:end]), given[end + 1 :]
    place, file = Path.cwd(), args.cell.resolve()
    os.chdir(file.parent)
    cell = Cell.model_validate_json(file.read_text("utf-8"))
    if args.action == "agent":
        relay = Relay(cell)
        try:
            relay.serve()
        finally:
            if relay.child:
                with suppress(OSError):
                    relay.child.stdin.close()
                # A moment for writing down a renewed sign-in.
                with suppress(subprocess.TimeoutExpired):
                    relay.child.wait(2)
            if relay.names:
                docker("container", "rm", "--force", *relay.names)
        return
    line = check_command(cell, place, command)
    sys.exit(subprocess.run(line, stdin=subprocess.DEVNULL).returncode)


if __name__ == "__main__":
    main()
