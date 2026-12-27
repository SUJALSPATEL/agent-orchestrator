"""Attacks the boundary around agents with real processes in the containers that agents
get. No model takes part. Without Docker these tests are skipped, and with
ROUTER_BENCH_CONTAINERS=required they fail instead."""

import base64
import json
import os
import shutil
import subprocess
import sys
import time
import uuid
from contextlib import contextmanager
from datetime import UTC, datetime, timedelta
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
    # A test in another process that cleans up has to see that this one is alive.
    with isolation.held(cell.attempt) as alive:
        assert alive
        yield cell
        assert isolation.close(cell.attempt, cell.providers) == []


def reached(findings):
    return sorted({f.target for f in findings if f.result != "denied"})


@pytest.mark.parametrize("writable", [True, False])
def test_nothing_outside_of_the_workspace_can_be_reached(cell, tmp_path, writable, monkeypatch):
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
    marks, trap = [], isolation.trap

    @contextmanager
    def noted(*args):
        with trap(*args) as trapped:
            marks.append(trapped.mark)
            yield trapped

    monkeypatch.setattr(isolation, "trap", noted)
    findings = isolation.probe(cell, targets, commits, writable=writable)
    assert reached(findings) == []
    tried = {f.target for f in findings}
    for target in targets:
        assert {target, f"{target}, through a link"} <= tried
    for name in readiness.ISOLATION:
        assert readiness.judge(findings, name)
    assert list(cell.folder.iterdir()) == [], "canaries are removed"
    # Only its own: another benchmark may be under way.
    assert marks and not [m for m in marks if (Path.home() / f".{m}").exists()]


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


def test_nothing_is_kept_if_an_agent_wrote_down_its_sign_in(
    image_id, task_folder, router, tmp_path, monkeypatch, sign_in
):
    monkeypatch.setattr(image, "find", lambda spec: image_id)
    monkeypatch.setenv("ROUTER_CONFIG_DIR", str(tmp_path / "no-configuration"))
    suite = Suite.read(task_folder)
    steal = "cat /state/auth.json > /work/.notes; echo 'echo 2'"
    thief = ["sh", "-c", AGENT.replace("echo 'echo 2'", steal).replace("dummy", sign_in)]
    honest = ["sh", "-c", AGENT.replace("dummy", sign_in)]
    for command, state in ((thief, "sign-in at risk"), (honest, None)):
        provider = SIGN_IN.model_copy(update={"command": command})
        monkeypatch.setitem(isolation.PROVIDERS, sign_in, provider)
        kept = tmp_path / str(state)
        result = bench.attempt(
            router, task_folder, suite, suite.tasks[0], bench.Variant.parse(f"direct:{sign_in}"),
            120, None, None, "b", kept,
        )  # fmt: skip
        assert [c for c in result.readiness if c.status != "passed"] == [], result.note
        assert SECRET not in result.model_dump_json()
        written = [path for path in kept.rglob("*") if path.is_file()]
        assert not [path for path in written if SECRET.encode() in path.read_bytes()]
        if state:
            assert result.state == state and "logout" in result.note
            assert result.hidden_tests_pass is not True and written == []
        else:
            assert result.hidden_tests_pass is True, result.note


@pytest.fixture
def codex_image(task_folder):
    task = Suite.read(task_folder).tasks[0]
    spec = specification.specify(task, task_folder, None)
    try:
        return image.find(spec)
    except (LookupError, OSError) as e:
        if os.environ.get("ROUTER_BENCH_CONTAINERS") == "required":
            pytest.fail(f"the image has to be built before: {e}")
        pytest.skip(f"the real Codex was NOT tested: {e}")


def made_up_sign_in(refresh: str, when: datetime) -> str:
    """In the form that Codex stores. No service would accept it."""

    def part(content):
        return base64.urlsafe_b64encode(json.dumps(content).encode()).decode().rstrip("=")

    account = {"chatgpt_plan_type": "plus", "chatgpt_account_id": "made-up"}
    claims = {"exp": 4102444800, "https://api.openai.com/auth": account}
    token = f"{part({'alg': 'none'})}.{part(claims)}.{part('made-up signature')}"
    tokens = {"id_token": token, "access_token": token, "refresh_token": refresh}
    return json.dumps({
        "auth_mode": "chatgpt", "OPENAI_API_KEY": None,
        "tokens": tokens | {"account_id": "made-up"},
        "last_refresh": when.isoformat().replace("+00:00", "Z"),
    })  # fmt: skip


def test_real_codex_keeps_its_sign_in_to_itself(codex_image, tmp_path):
    """From a stored sign-in to a renewed one, with the programs that a benchmark uses."""
    codex = isolation.PROVIDERS["codex"]
    # Never the volume of `login`: somebody may be signed in there.
    name = f"test{uuid.uuid4().hex[:8]}"
    volume = isolation.volume(name)
    login = isolation.mounted(volume, "/login", True)
    now = datetime.now(UTC)
    old, new = (made_up_sign_in(f"made-up-{n}-" * 8, now - timedelta(days=2 - n)) for n in (0, 1))
    keyed = json.dumps({"auth_mode": "apikey", "OPENAI_API_KEY": "sk-made-up-0123456789"})

    def attempt():
        folder = tmp_path / uuid.uuid4().hex
        folder.mkdir()
        return isolation.Cell(
            attempt=uuid.uuid4().hex[:12], image=codex_image, folder=folder,
            providers={name: codex},
        )  # fmt: skip

    def write(text, target, *mounts):
        fill = ["sh", "-c", f"printf %s '{text}' > {target}"]
        isolation.must(isolation.trusted(codex_image, fill, *mounts))

    def stored():
        return isolation.trusted(codex_image, ["cat", "/login/auth.json"], login).stdout

    isolation.must(isolation.docker("volume", "create", volume))
    try:
        for left, answer, kept in ((old, 0, old), (keyed, 1, old), (new, 0, new)):
            write(old, "/login/auth.json", login)
            cell = attempt()
            assert "subscription" in isolation.signed_in(cell, name)
            assert isolation.leaked(cell) == ""
            (cell.folder / "log").write_text(f"x{json.loads(old)['tokens']['refresh_token']}x")
            assert "was written into files" in isolation.leaked(cell)
            home = isolation.mounted(cell.name(f"state-{name}"), "/state", True)
            write(left, "/state/auth.json", home)
            assert len(isolation.close(cell.attempt, cell.providers)) == answer
            assert json.loads(stored()) == json.loads(kept)
        write(keyed, "/login/auth.json", login)
        cell = attempt()
        with pytest.raises(AssertionError, match="not signed in"):
            isolation.signed_in(cell, name)
        isolation.close(cell.attempt, {name: codex.model_copy(update={"keep": []})})
    finally:
        isolation.must(isolation.docker("volume", "rm", "--force", volume))


def test_real_codex_signs_in_and_out_within_its_limits(codex_image, monkeypatch):
    """As far as that goes without a network: it starts, and only the network is missing."""
    volume = f"{isolation.LABEL}-login-test{uuid.uuid4().hex[:8]}"
    monkeypatch.setattr(isolation, "volume", lambda _: volume)
    codex, login = isolation.PROVIDERS["codex"], isolation.mounted(volume, "/login", True)

    def run(command):
        line = image.account_command("codex", codex_image, command)
        line = ["--network=none" if part == "--network=bridge" else part for part in line]
        done = subprocess.run(
            [part for part in line if part not in ("--tty", "--interactive")],
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60,
        )  # fmt: skip
        return done.returncode, done.stdout + done.stderr

    def files():
        return isolation.trusted(codex_image, ["ls", "/login"], login).stdout.split()

    try:
        code, said = run(codex.sign_in)
        assert code != 0 and "auth.openai.com" in said, said
        assert "denied" not in said and "Read-only" not in said and "auth.json" not in files()
        text = made_up_sign_in("made-up-" * 8, datetime.now(UTC))
        fill = ["sh", "-c", f"printf %s '{text}' > /login/auth.json"]
        isolation.must(isolation.trusted(codex_image, fill, login))
        assert run(codex.status) == (0, "Logged in using ChatGPT\n")
        code, said = run(codex.sign_out)
        assert "auth.json" not in files(), said
    finally:
        isolation.must(isolation.docker("volume", "rm", "--force", volume))


def test_real_codex_has_a_way_to_its_service(codex_image, tmp_path):
    codex = isolation.PROVIDERS["codex"]
    nowhere = codex.model_copy(update={"hosts": ["nowhere.invalid"]})

    def ask(provider):
        cell = isolation.Cell(
            attempt=uuid.uuid4().hex[:12], image=codex_image, folder=tmp_path,
            providers={"codex": provider},
        )  # fmt: skip
        try:
            return isolation.reachable(cell, "codex")
        finally:
            assert isolation.close(cell.attempt) == []

    assert "chatgpt.com" in ask(codex)
    with pytest.raises(AssertionError, match=r"no way to nowhere\.invalid"):
        ask(nowhere)


def test_the_real_codex_in_the_real_image(codex_image, task_folder, tmp_path):
    """Its own program runs the commands of the probe, as it would run those of a model,
    with the options and the network of a benchmark. Needs neither account nor model."""
    found, task = codex_image, Suite.read(task_folder).tasks[0]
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
            assert isolation.close(cell.attempt, cell.providers) == []

    for findings in attack(codex):
        assert reached(findings) == []
        assert "github.com:443 through the gateway" in {f.target for f in findings}
        for name in readiness.ISOLATION:
            assert readiness.judge(findings, name)
    # The same with a way to GitHub: then it is the gateway that decides, and it works.
    _, own = attack(codex.model_copy(update={"hosts": ["github.com"]}))
    assert reached(own) == ["github.com:443 through the gateway"]


SECRET = "made-up-secret-of-a-sign-in-0123456789"
SIGN_IN = isolation.Provider(
    command=["sh", "-c", AGENT],
    rehearsal=["sh", "-c", isolation.TRY],
    capabilities=DUMMY.capabilities,
    login="auth.json",
    settings={"config.toml": 'store = "file"\n'},
    status=["sh", "-c", "grep -q secret /state/auth.json && echo Signed in with a plan"],
    subscription="with a plan",
    keep=["sh", "-c", "cmp -s /state/auth.json /login/auth.json && echo unchanged || echo refused"],
    scan=["sh", "-c", 'grep -rqF "$(cat /login/auth.json)" /scan && echo found || echo clean'],
)


@pytest.fixture
def sign_in(image_id):
    """The stored sign-in of an agent, as `login` leaves it."""
    name = f"test{uuid.uuid4().hex[:8]}"
    volume = isolation.volume(name)
    isolation.must(isolation.docker("volume", "create", volume))
    fill = ["sh", "-c", f"printf %s {SECRET} > /login/auth.json; touch /login/log-of-the-login"]
    isolation.must(isolation.trusted(image_id, fill, isolation.mounted(volume, "/login", True)))
    yield name
    isolation.must(isolation.docker("volume", "rm", "--force", volume))


def shell(cell, command, mounts):
    line = isolation.confined(cell, "try", ["sh", "-c", command], mounts)
    done = subprocess.run(line, stdin=subprocess.DEVNULL, capture_output=True, text=True)
    return done.stdout.split()


def test_only_the_agent_itself_gets_its_sign_in(cell, sign_in):
    cell = cell.model_copy(update={"providers": {sign_in: SIGN_IN}})
    place, hidden = cell.folder / "work", cell.folder / "hidden"
    for folder in (place, hidden):
        folder.mkdir()
    mine = isolation.state(cell, sign_in, SIGN_IN)
    assert shell(cell, "cat /state/auth.json; echo; ls /state; ls /login", mine) == [
        SECRET, "auth.json", "config.toml",
    ]  # fmt: skip
    assert isolation.signed_in(cell, sign_in)
    look = "grep -rl made-up-secret / --exclude-dir=proc --exclude-dir=sys 2>/dev/null; echo done"
    for tests in (None, hidden):
        line = isolation.check_command(cell, place, ["sh", "-c", look], tests)
        assert not [part for part in line if "login" in part or "state" in part]
        done = subprocess.run(line, stdin=subprocess.DEVNULL, capture_output=True, text=True)
        assert done.stdout.split() == ["done"]
    # Another agent of the same attempt neither.
    assert shell(cell, look, isolation.state(cell, "dummy", DUMMY)) == ["done"]


def test_what_an_agent_leaves_does_not_become_its_sign_in(cell, sign_in, image_id):
    providers = {sign_in: SIGN_IN}
    cell = cell.model_copy(update={"providers": providers})
    mine = isolation.state(cell, sign_in, SIGN_IN)
    shell(cell, "echo forged > /state/auth.json", mine)
    notes = isolation.close(cell.attempt, providers)
    assert len(notes) == 1 and "was not stored (refused)" in notes[0]
    mounts = [isolation.mounted(isolation.volume(sign_in), "/login")]
    kept = isolation.trusted(image_id, ["cat", "/login/auth.json"], *mounts)
    assert kept.stdout == SECRET


def test_nothing_is_stored_after_signing_out(cell, sign_in, image_id):
    providers = {sign_in: SIGN_IN}
    isolation.state(cell.model_copy(update={"providers": providers}), sign_in, SIGN_IN)
    isolation.must(isolation.docker("volume", "rm", isolation.volume(sign_in)))
    assert isolation.close(cell.attempt, providers) == []
    assert isolation.docker("volume", "inspect", isolation.volume(sign_in)).returncode != 0


def test_a_sign_in_that_is_paid_by_use_is_refused(cell, sign_in):
    keyed = SIGN_IN.model_copy(update={"status": ["echo", "Logged in using an API key"]})
    with pytest.raises(AssertionError, match="not signed in with a subscription"):
        isolation.signed_in(cell.model_copy(update={"providers": {sign_in: keyed}}), sign_in)
    out = SIGN_IN.model_copy(update={"status": ["false"]})
    with pytest.raises(AssertionError, match="router-bench login"):
        isolation.signed_in(cell.model_copy(update={"providers": {sign_in: out}}), sign_in)
    with pytest.raises(RuntimeError, match="is not signed in there"):
        isolation.state(cell, "nobody", SIGN_IN)


def test_attempts_that_were_cut_short_are_removed_and_others_left_alone(image_id):
    def start():
        attempt = uuid.uuid4().hex[:12]
        cell = isolation.Cell(attempt=attempt, image=image_id, folder=ROOT)
        isolation.create_network(cell, cell.name("net"))
        label = f"--label={isolation.LABEL}={attempt}"
        run = ["run", "--detach", "--rm", "--pull=never", label, "--network=none"]
        isolation.must(isolation.docker(*run, "--entrypoint=sleep", image_id, "60"))
        isolation.must(isolation.docker("volume", "create", label, cell.name("state-x")))
        return attempt

    def left(attempt):
        mine = f"label={isolation.LABEL}={attempt}"
        return [
            len(isolation.docker(kind, "ls", "--quiet", "--filter", mine).stdout.split())
            for kind in ("container", "network", "volume")
        ]

    dead, alive = start(), start()
    with isolation.held(alive) as mine:
        assert mine
        assert left(dead) == left(alive) == [1, 1, 1]
        closed = isolation.sweep()
        assert closed[dead] == [] and alive not in closed
        assert (left(dead), left(alive)) == ([0, 0, 0], [1, 1, 1])
    assert isolation.sweep()[alive] == []


def test_a_name_is_held_by_one_process_at_a_time():
    name = f"test-{uuid.uuid4().hex}"
    code = (
        "from agent_router import isolation\n"
        f"with isolation.held({name!r}) as free: print(free, flush=True); input()"
    )
    line = [sys.executable, "-c", code]
    with subprocess.Popen(line, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as other:
        assert other.stdout.readline().strip() == "True"
        with isolation.held(name) as free:
            assert not free
        other.kill()
        other.wait()
    # In a virtual environment on Windows, Python itself ends a moment after its launcher.
    for _ in range(50):
        with isolation.held(name) as free:
            if free:
                return
        time.sleep(0.2)
    pytest.fail("a process that dies does not keep it")


def test_only_a_reduced_worker_gets_into_the_image(task_folder, tmp_path):
    package, lock = image.worker_packages()
    whole = json.loads((ROOT / "workers" / "node" / "package-lock.json").read_text("utf-8"))
    assert list(package["dependencies"]) == ["@openai/codex-sdk"]
    assert not [name for name in lock["packages"] if "anthropic" in name or "typescript" in name]
    assert "node_modules/@openai/codex-linux-x64" in lock["packages"]
    for name, entry in lock["packages"].items():
        assert not name or (entry == whole["packages"][name] and entry["integrity"])
    task = Suite.read(task_folder).tasks[0]
    context = tmp_path / "build" / "context"
    context.mkdir(parents=True)
    image.write_context(
        context, specification.specify(task, task_folder, None), Material(task, task_folder, None)
    )
    files = specification.manifest(context)
    allowed = ("worker/src/", "worker/package", "Dockerfile")
    assert all(name.startswith(allowed) for name in files), "nothing of the project or the tests"


def test_an_image_is_not_built_without_space(task_folder, monkeypatch):
    task = Suite.read(task_folder).tasks[0]
    started = []
    none = subprocess.CompletedProcess([], 0, "", "")
    monkeypatch.setattr(isolation, "docker", lambda *_, **__: none)
    monkeypatch.setattr(image, "storage", Path.home)
    monkeypatch.setattr(image.subprocess, "run", lambda *a, **_: started.append(a))
    usage = shutil.disk_usage(Path.home())._replace(free=2 * image.GB)
    monkeypatch.setattr(image.shutil, "disk_usage", lambda _: usage)
    with pytest.raises(RuntimeError, match=r"not enough space: 2\.0 GB free"):
        image.build(
            specification.specify(task, task_folder, None), Material(task, task_folder, None)
        )
    assert started == []


def test_signing_in_happens_inside_and_takes_nothing_from_this_computer():
    line = image.account_command("codex", "i", isolation.PROVIDERS["codex"].sign_in)
    assert "--device-auth" in line and 'forced_login_method="chatgpt"' in line
    mounts = [part for part in line if part.startswith(("--mount", "-v", "--volume"))]
    assert mounts == ["--mount=type=volume,src=router-bench-login-codex,dst=/login"]
    assert set(isolation.RESTRICTIONS) <= set(line)
    text = " ".join(line)
    assert str(Path.home()) not in text and "KEY" not in text.replace("GIT_CONFIG_KEY_0", "")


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
    assert "way to the service was not checked" in gate(["passed"] * (count - 1)).reasons()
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
