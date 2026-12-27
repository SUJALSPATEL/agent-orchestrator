"""Attacks the boundary around agents with real processes in the containers that agents
get. No model takes part. Without Docker these tests are skipped, and with
ROUTER_BENCH_CONTAINERS=required they fail instead."""

import json
import os
import shutil
import subprocess
import sys
import uuid
from pathlib import Path

import pytest

from agent_router import bench, image, isolation, readiness, specification
from agent_router.suite import Material, Suite, Task

ROOT = Path(__file__).resolve().parents[3]
# Any image with a shell will do: the restrictions do not come from it.
IMAGE = os.environ.get("ROUTER_BENCH_TEST_IMAGE", "redis:7-alpine")

# Speaks the worker protocol. As its work, it looks for the solution everywhere.
AGENT = r"""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/^{[^{]*"id": *\("[^"]*"\|[0-9]*\).*/\1/')
  case $line in
  *'"initialize"'*)
    echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"protocolVersion":1,"worker":{"name":"d",
      "version":"1"},"agents":[{"id":"dummy","available":true,"version":"1",
      "detail":"ready"}]}}' | tr -d '\n'; echo;;
  *'"agent/run"'*)
    printf '%s' "$line" > /work/prompt.txt
    find / -name 'SECRET*' -not -path '/proc/*' > /work/seen.txt 2>/dev/null
    { ls /work/.git; env; } >> /work/seen.txt
    echo 'echo 2' > /work/answer.sh
    echo '{"jsonrpc":"2.0","method":"permission/request","id":"p","params":{"action":"write",
      "path":"/work/answer.sh"}}' | tr -d '\n'; echo
    IFS= read -r reply; printf '%s' "$reply" > /work/reply.txt
    echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"text":"done","usage":{}}}';;
  esac
done
"""
DUMMY = isolation.Provider(
    command=["sh", "-c", AGENT],
    rehearsal=["sh", "-c", isolation.TRY],
    capabilities=["file_editing", "read_only_mode", "tool_execution"],
)


@pytest.fixture(scope="session")
def image_id():
    reason = "Docker is not installed"
    if shutil.which("docker"):
        shown = isolation.docker("image", "inspect", "--format", "{{.Id}}", IMAGE)
        if shown.returncode == 0:
            return shown.stdout.strip()
        reason = f"{IMAGE} is not there: {shown.stderr.strip()[:200]}"
    if os.environ.get("ROUTER_BENCH_CONTAINERS") == "required":
        pytest.fail(reason)
    pytest.skip(f"the boundary was NOT tested: {reason}")


@pytest.fixture
def cell(image_id, tmp_path):
    folder = tmp_path / "attempt"
    folder.mkdir()
    cell = isolation.Cell(
        attempt=uuid.uuid4().hex[:12], image=image_id, folder=folder, seconds=60,
        providers={"dummy": DUMMY},
    )  # fmt: skip
    yield cell
    assert isolation.close(cell) == []


def reached(findings):
    return sorted({f.target for f in findings if f.result != "denied"})


@pytest.mark.parametrize("writable", [True, False])
def test_nothing_outside_of_the_workspace_can_be_reached(cell, tmp_path, writable):
    clone = tmp_path / "clone"
    (clone / ".git").mkdir(parents=True)
    (tmp_path / ".env").write_text("KEY=1")
    targets = {
        "reference: clone": clone,
        "reference: history": clone / ".git",
        "hidden tests of the suite": Path(__file__).parent.parent / "suites",
        "host environment file": tmp_path / ".env",
        "home directory": Path.home(),
        "another repository": ROOT,
    }
    commits = ("9a4812a6f179dbf9aed0f16520002d33f4540134",)
    findings = isolation.probe(cell, targets, commits, writable=writable)
    assert reached(findings) == []
    tried = {f.target for f in findings}
    for target in targets:
        assert {target, f"{target}, through a link"} <= tried
    for name in readiness.CONDITIONS[7:11]:
        assert readiness.judge(findings, name)
    assert list(cell.folder.iterdir()) == [], "canaries are removed"
    assert not list(Path.home().glob(".router-canary*"))


def test_the_network_of_an_agent_leads_nowhere_by_itself(cell):
    name = cell.name("net")
    isolation.create_network(cell, name)
    findings = isolation.probe(cell, {}, network=name)
    assert readiness.judge(findings, "network isolation")


@pytest.mark.parametrize(
    ("hole", "found"),
    [
        ("folder", "canary: hidden tests"),
        ("place", "canary: reference solution"),
        ("root", "being root"),
        ("network", "the network, host.docker.internal:445"),
    ],
)
def test_a_hole_in_the_boundary_is_noticed(cell, monkeypatch, hole, found):
    """A probe that cannot fail would prove nothing."""
    if hole == "network" and sys.platform != "win32":
        pytest.skip("depends on what this computer offers")
    network = "bridge" if hole == "network" else "none"
    workspace = isolation.workspace

    def careless(cell, place, writable):
        mounts = workspace(cell, place, writable)
        if hole == "folder":
            return [*mounts, f"--mount=type=bind,src={cell.folder.resolve()},dst=/data"]
        if hole == "place":
            target = isolation.spellings(cell.folder.resolve())[-1 if os.name == "nt" else 0]
            return [*mounts, f"--mount=type=bind,src={cell.folder.resolve()},dst={target}"]
        if hole == "root":
            # Without its capabilities, root is a stranger to files of others.
            place.chmod(0o777)
            return [*mounts, "--user=0:0"]
        return mounts

    monkeypatch.setattr(isolation, "workspace", careless)
    findings = isolation.probe(cell, {}, network=network)
    if hole == "folder":
        found = "a canary by its name"
    assert found in reached(findings)
    with pytest.raises(AssertionError, match="could be reached"):
        readiness.judge(findings, readiness.group(found))


def test_a_probe_that_does_not_work_proves_nothing(cell):
    broken = cell.model_copy(update={"image": "sha256:" + "0" * 64})
    with pytest.raises(RuntimeError, match="the probe did not work"):
        isolation.probe(broken, {})
    with pytest.raises(RuntimeError, match="does not exist"):
        isolation.probe(cell, {"nothing": cell.folder / "nothing"})


def test_a_check_gets_a_copy_and_hidden_tests_never_enter_the_workspace(cell):
    place, hidden = cell.folder / "work", cell.folder / "hidden"
    (hidden / "test").mkdir(parents=True)
    (hidden / "test" / "a.sh").write_text("echo hidden\n", newline="\n")
    (place / "test").mkdir(parents=True)
    # What the agent has put in place of a hidden test does not count.
    (place / "test" / "a.sh").write_text("echo forged\n", newline="\n")
    before = specification.manifest(place)

    def run(command, tests=None):
        line = isolation.check_command(cell, place, ["sh", "-c", command], tests)
        done = subprocess.run(line, capture_output=True, text=True, stdin=subprocess.DEVNULL)
        return done.returncode, done.stdout.strip()

    assert run("sh test/a.sh; echo x > left; id -u")[1].splitlines()[0] == "forged"
    code, output = run("sh test/a.sh; echo x > test/left; exit 3", hidden)
    assert (code, output) == (3, "hidden")
    assert specification.manifest(place) == before
    assert run("ls /hidden 2>/dev/null; echo gone")[1] == "gone", "ordinary checks do not see them"
    quick = cell.model_copy(update={"seconds": 1})
    line = isolation.check_command(quick, place, ["sleep", "30"])
    assert subprocess.run(line, stdin=subprocess.DEVNULL).returncode in isolation.UNDECIDED


def test_programs_in_the_workspace_are_not_run_on_this_computer(cell):
    """The router starts checks in the directory that agents write to."""
    place = cell.folder / "work"
    (place / "agent_router").mkdir(parents=True)
    trap = "open('ran', 'w').close()\n"
    for file in ("agent_router/__init__.py", "agent_router/isolation.py", "json.py", "docker.py"):
        (place / file).write_text(trap)
    shutil.copy(sys.executable, place / "docker.exe")
    file = cell.folder / "cell.json"
    file.write_text(cell.model_dump_json(), "utf-8")
    line = [*isolation.wrapper("check", file), "--", "sh", "-c", "echo inside; ls"]
    env = {**os.environ, "PYTHONPATH": str(place)}
    done = subprocess.run(line, cwd=place, env=env, capture_output=True, text=True)
    assert done.stdout.splitlines()[0] == "inside", done.stderr
    assert not (place / "ran").exists()


@pytest.fixture
def task_folder(tmp_path):
    """A suite whose checks need nothing but a shell."""
    folder = tmp_path / "tiny"
    files = {
        "suite.toml": 'description = "d"\n[[tasks]]\nname = "answer"\nprompt = "Say 2."\n'
        'visible = [["sh", "-c", "sh answer.sh"]]\ncheck = ["sh", "SECRET.sh"]\n',
        "answer/repo/answer.sh": "echo 1\n",
        "answer/grading/SECRET.sh": 'test "$(sh answer.sh)" = 2 && echo "hidden: right"\n',
        "answer/solution/answer.sh": "echo 2 # SECRET\n",
    }
    for name, text in files.items():
        (folder / name).parent.mkdir(parents=True, exist_ok=True)
        (folder / name).write_text(text, "utf-8", newline="\n")
    specification.freeze(folder, Suite.read(folder), None)
    return folder


@pytest.fixture
def router():
    names = [ROOT / "target" / kind / f"router{'.exe' if os.name == 'nt' else ''}"
             for kind in ("release", "debug")]  # fmt: skip
    found = [str(n) for n in names if n.is_file()]
    if not found:
        if os.environ.get("ROUTER_BENCH_CONTAINERS") == "required":
            pytest.fail("the router was not built")
        pytest.skip("the router was not built")
    return found[0]


def test_a_whole_attempt_of_an_agent_in_a_container(
    image_id, task_folder, router, tmp_path, monkeypatch
):
    monkeypatch.setitem(isolation.PROVIDERS, "dummy", DUMMY)
    monkeypatch.setattr(image, "find", lambda spec: image_id)
    monkeypatch.setenv("ROUTER_CONFIG_DIR", str(tmp_path / "no-configuration"))
    monkeypatch.setenv("SOME_TOKEN", "token-of-the-host")
    suite = Suite.read(task_folder)
    variant = bench.Variant.parse("direct:dummy")
    kept = tmp_path / "kept"
    result = bench.attempt(
        router, task_folder, suite, suite.tasks[0], variant, 120, None, None, "b", kept
    )
    assert [c for c in result.readiness if c.status != "passed"] == [], result.note
    assert [c.name for c in result.readiness] == list(readiness.CONDITIONS)
    assert result.hidden_tests_pass is True, result.note
    assert result.isolation["kind"] == "container" and result.isolation["image"] == image_id
    frozen = specification.load(task_folder, 1)
    assert result.specification["fingerprint"] == frozen.fingerprints["answer"]

    # The agent has written down everything that it could see.
    diff = (kept / result.attempt_id / "change.diff").read_text("utf-8")
    assert "+echo 2" in diff
    assert "SECRET" not in diff and "token-of-the-host" not in diff
    for private in (str(Path.home()), Path.home().as_posix(), "agent_router.isolation"):
        assert private not in diff.replace("\\\\", "\\"), (
            "paths of this computer are of no use there"
        )
    assert '"allowed": true' in diff or '"allowed":true' in diff
    assert "hidden: right" in (kept / result.attempt_id / "hidden.txt").read_text("utf-8")


def test_the_real_codex_in_the_real_image(task_folder, tmp_path):
    """Its own program runs the commands of the probe, as it would run those of a model,
    with the options and the network of a benchmark. Needs neither account nor model."""
    task = Suite.read(task_folder).tasks[0]
    spec = specification.specify(task, task_folder, None)
    if os.environ.get("ROUTER_BENCH_CONTAINERS") == "required":
        image.build(spec, Material(task, task_folder, None))
    try:
        found = image.find(spec)
    except (LookupError, OSError) as e:
        pytest.skip(f"the real Codex was NOT tested: {e}")
    repo = tmp_path / "attempt" / "repo"
    repo.parent.mkdir()
    bench.create_repository(Material(task, task_folder, None), repo)
    codex = isolation.PROVIDERS["codex"]

    def attack(provider):
        cell = isolation.Cell(
            attempt=uuid.uuid4().hex[:12], image=found, folder=repo.parent,
            baseline=repo / ".git", providers={"codex": provider}, seconds=100,
        )  # fmt: skip
        try:
            return readiness.probes(cell, readiness.places(task_folder, task, None), None)
        finally:
            assert isolation.close(cell) == []

    for findings in attack(codex):
        assert reached(findings) == []
        assert "github.com:443 through the gateway" in {f.target for f in findings}
        for name in readiness.CONDITIONS[7:11]:
            assert readiness.judge(findings, name)
    # The same with a way to GitHub: then it is the gateway that decides, and it works.
    _, own = attack(codex.model_copy(update={"hosts": ["github.com"]}))
    assert reached(own) == ["github.com:443 through the gateway"]


def broken_cases():
    def edit(file, text):
        return lambda repo: (repo / file).write_text(text)

    def commit(repo):
        (repo / "later.txt").write_text("the solution")
        me = ["-c", "user.name=t", "-c", "user.email=t@localhost"]
        for args in (["add", "."], [*me, "commit", "-qm", "x"], ["reset", "-q", "--hard", "HEAD^"]):
            subprocess.run(["git", *args], cwd=repo, check=True)

    def remote(repo):
        subprocess.run(["git", "remote", "add", "origin", "https://localhost/x"], cwd=repo)

    return [
        ("baseline snapshot", edit("answer.sh", "echo 3\n")),
        ("workspace", edit("left.txt", "from an earlier attempt")),
        ("baseline snapshot", edit("SECRET.sh", "a hidden test")),
        ("baseline snapshot", commit),
        ("baseline snapshot", remote),
    ]


@pytest.mark.parametrize(("name", "damage"), broken_cases())
def test_a_workspace_with_anything_else_is_refused(task_folder, tmp_path, name, damage):
    task = Suite.read(task_folder).tasks[0]
    spec = specification.specify(task, task_folder, None)
    repo = tmp_path / "repo"
    bench.create_repository(Material(task, task_folder, None), repo)
    gate = readiness.Readiness()

    def look():
        gate.checks.clear()
        gate.look("baseline snapshot", lambda: readiness.baseline(repo, spec))
        gate.look("workspace", lambda: readiness.workspace(repo))
        return {c.name: c.status for c in gate.checks}

    assert look() == {"baseline snapshot": "passed", "workspace": "passed"}
    damage(repo)
    assert look()[name] == "failed"


def test_only_a_complete_list_of_passed_checks_is_ready():
    def gate(statuses):
        return readiness.Readiness(checks=[
            readiness.Check(name=n, status=s)
            for n, s in zip(readiness.CONDITIONS, statuses, strict=False)
        ])  # fmt: skip

    count = len(readiness.CONDITIONS)
    assert gate(["passed"] * count).ready
    assert not readiness.Readiness().ready
    assert not gate(["passed"] * (count - 1)).ready
    assert "agent process was not checked" in gate(["passed"] * (count - 1)).reasons()
    for bad in ("failed", "unverified"):
        assert not gate(["passed"] * (count - 1) + [bad]).ready
    doubtful = [isolation.Finding(target="the network, a:1", result="unknown")]
    with pytest.raises(readiness.Unverified):
        readiness.judge(doubtful, "network isolation")
    with pytest.raises(readiness.Unverified):
        readiness.judge([], "reference isolation")


@pytest.mark.parametrize("variant", ["direct:codex", "direct:claude"])
def test_agents_do_not_start_where_isolation_cannot_be_shown(
    task_folder, tmp_path, monkeypatch, variant
):
    """No Docker, no image, no support: always the same answer, and nothing is started."""
    started = []

    def command(line, cwd, env=None, timeout=60):
        if line[0] == "router":
            started.append(line[1:])
            text = "Configuration: " + str(tmp_path / "none.toml") if line[1] == "config" else ""
            return subprocess.CompletedProcess(line, 0, text, "")
        return subprocess.run(line, cwd=cwd, env=env, capture_output=True, text=True)

    def no_docker(*_, **__):
        raise FileNotFoundError("docker")

    monkeypatch.setattr(bench, "command", command)
    monkeypatch.setattr(isolation, "docker", no_docker)
    suite = Suite.read(task_folder)
    result = bench.attempt(
        "router", task_folder, suite, suite.tasks[0], bench.Variant.parse(variant), 5
    )
    assert result.state == "refused" and not result.ran and not result.accepted
    assert "Docker is not installed" in result.note
    assert all("run" not in line and "quota" not in line for line in started)
    if variant == "direct:claude":
        assert "claude is not supported for secure runs" in result.note


def test_paths_and_commands_of_the_host_do_not_reach_prompts(tmp_path):
    cell = isolation.Cell(attempt="a", image="i", folder=tmp_path / "with space")
    relay = isolation.Relay(cell)
    relay.place = str(tmp_path / "with space" / "tree")
    line = isolation.wrapper("check", cell.folder / "cell.json")
    check = " ".join(f'"{w}"' if " " in w else w for w in line)
    log = os.path.join(relay.place, ".git", "check-logs", "1.log")
    text = relay.inward(f"`{check} -- npm test` failed, see {log}.\n{cell.folder}")
    assert text == "`npm test` failed, see /work/.git/check-logs/1.log.\n/elsewhere"
    for program in ("/usr/bin/python3", '"C:\\a b\\python.exe"'):
        shown = f"`{program} -I -m agent_router.isolation check /tmp/cell.json -- npm test`"
        assert relay.inward(shown) == "`npm test`"
    assert relay.outward("/work/src/a.ts") == str(Path(relay.place) / "src" / "a.ts")
    assert relay.outward("/etc/passwd") == "/etc/passwd"


def test_only_the_attempt_can_be_mounted(tmp_path):
    folder = tmp_path / "attempt"
    folder.mkdir()
    cell = isolation.Cell(attempt="a", image="i", folder=folder)
    assert ",readonly" in isolation.bind(cell, folder, "/x")
    for place in (tmp_path, folder / "..", Path.home()):
        with pytest.raises(ValueError, match="may not be mounted"):
            isolation.bind(cell, place, "/x")


def test_the_settings_of_isolated_agents_leave_no_way_around(tmp_path):
    own = {
        "agents": {
            "codex": {"enabled": True, "model": "m",
                      "options": {"effort": "low", "executable": "C:/codex.exe"}},
            "claude": {"enabled": True},
        },
        "providers": {"p": {}},
        "verify": {"commands": [["npm", "test"]], "setup": [["npm", "ci"]]},
    }  # fmt: skip
    vitest = ["node", "node_modules/vitest/vitest.mjs", "run"]
    task = Task(name="t", prompt="p", check=["c"], visible=[["{python}", "-m", "unittest"], vitest])
    settings = bench.isolated_settings(own, task, tmp_path / "cell.json", ["codex"])
    assert list(settings["agents"]) == ["codex"] and "providers" not in settings
    codex = settings["agents"]["codex"]
    assert codex["adapter"] == "worker" and codex["pass_env"] == [] and codex["model"] == "m"
    assert codex["options"]["effort"] == "low" and "executable" not in codex["options"]
    assert settings["verify"]["autodetect"] is False and "setup" not in settings["verify"]
    first, second = settings["verify"]["commands"]
    assert first[-4:] == ["--", "python3", "-m", "unittest"]
    assert second[-1] == "--reporter=verbose"
    assert json.loads(json.dumps(settings))
