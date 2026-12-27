import json
import shutil
import subprocess
from pathlib import Path

import pytest

from agent_router import bench, specification
from agent_router.suite import Amendment, Material, Source, Suite, Task, create_repository

SUITES = Path(__file__).parent.parent / "suites"

# Only ever add lines. A stored specification that changes would change what
# earlier results mean.
FROZEN = {
    ("basics", 1): "b0416b409ad07d4700e636dbf7a2cd78baa354597761a56b7c0c80e54761b90c",
    ("engineering", 1): "a3fae40c8eb19ad02faed887c684176691f691c3c4fdf110bea293ed6487100d",
    ("history", 1): "b6e3861c0d177cb26f442a1f2218a98a36e5d49aa7dbdbe040388579ef265a6b",
    ("history", 2): "1ca2bff4f7743bf50d4651657e99c5c63f42fdddce453b67c231ce58fec925d1",
    ("history", 3): "2ec1db8ff4658dcaf95c7c144cdae0a1929a3dc44b81975cfb2be82eed3dad73",
}


def test_stored_specifications_never_change():
    found = {}
    for folder in SUITES.iterdir():
        for frozen in specification.versions(folder):
            assert frozen.verify() == [], f"{folder.name} {frozen.version}"
            found[folder.name, frozen.version] = frozen.fingerprint
    assert found == FROZEN


@pytest.mark.parametrize("name", ["basics", "engineering", "history"])
def test_suites_are_what_their_current_version_says(name):
    suite = Suite.read(SUITES / name)
    frozen = specification.load(SUITES / name, suite.version)
    assert [spec.task for spec in frozen.tasks] == [task.name for task in suite.tasks]
    for task in suite.tasks:
        spec = None if task.source else specification.specify(task, SUITES / name, None)
        assert specification.differences(task, frozen, spec) == []


def test_only_the_corrected_tasks_differ_between_the_versions():
    first, second, third = specification.versions(SUITES / "history")
    assert first.suite_hash == "f0cf0701c439298c", "as the records of the first results say"
    changed = {t for t in first.fingerprints if first.fingerprints[t] != second.fingerprints[t]}
    assert changed == {"exact_numbers", "json_tokens"}
    for old, new in zip(first.tasks, second.tasks, strict=True):
        assert old.baseline == new.baseline and old.reference == new.reference
        assert (new.version == 2) == (new.task in changed)
        # Agents are not told what the reference looks like.
        assert "1.1.0" not in new.prompt and str(new.reference)[:8] not in new.prompt
    later = {t for t in first.fingerprints if second.fingerprints[t] != third.fingerprints[t]}
    assert later == {"dashboard_orphan", "cli_through_link", "durable_option", "proxy_edge_cases"}
    for old, new in zip(second.tasks, third.tasks, strict=True):
        # Only the tests got better. What agents are told, and where they start, is the same.
        assert (old.prompt, old.baseline, old.reference) == (
            new.prompt, new.baseline, new.reference,
        )  # fmt: skip
        assert old.hidden_tests.keys() <= new.hidden_tests.keys()
        assert (new.hidden_tests != old.hidden_tests) == (new.task in later)


def test_every_changed_demand_has_a_reason():
    suite = Suite.read(SUITES / "history")
    for task in (t for t in suite.tasks if t.amendments):
        assert task.criteria and all(a.reason and a.basis for a in task.amendments)
        assert task.version > 1


@pytest.fixture
def small(tmp_path):
    folder = tmp_path / "small"
    shutil.copytree(SUITES / "basics", folder, ignore=shutil.ignore_patterns("specifications"))
    return folder


def write(folder, old, new, file="suite.toml"):
    text = (folder / file).read_text("utf-8")
    assert old in text
    (folder / file).write_text(text.replace(old, new, 1), "utf-8")


def test_a_changed_task_needs_a_new_version(small):
    freeze = lambda: specification.freeze(small, Suite.read(small), None)  # noqa: E731
    with pytest.raises(ValueError, match="never frozen"):
        specification.load(small, 1)
    first = freeze().read_bytes()
    assert freeze().read_bytes() == first, "freezing twice changes nothing"

    write(small, "Fix pages.py", "Repair pages.py")
    with pytest.raises(ValueError, match="off_by_one differs from its version 1 in prompt"):
        freeze()
    write(small, 'name = "off_by_one"', 'name = "off_by_one"\nversion = 2')
    with pytest.raises(ValueError, match="raise the version of the suite"):
        freeze()
    write(small, "description", "version = 2\ndescription")
    assert freeze().name == "v2.json"
    assert (small / "specifications" / "v1.json").read_bytes() == first


@pytest.mark.parametrize(
    ("file", "part"),
    [
        ("off_by_one/grading/test_grading.py", "hidden_tests"),
        ("off_by_one/repo/pages.py", "baseline"),
    ],
)
def test_other_files_are_another_specification(small, file, part):
    suite = Suite.read(small)
    specification.freeze(small, suite, None)
    frozen = specification.load(small, 1)
    task = suite.tasks[0]
    compare = lambda: specification.differences(  # noqa: E731
        task, frozen, specification.specify(task, small, None)
    )
    assert compare() == []
    text = (small / file).read_bytes()
    (small / file).write_bytes(text.replace(b"\r\n", b"\n").replace(b"\n", b"\r\n"))
    assert compare() == [], "line ends depend on the checkout"
    (small / file).write_bytes(text + b"# more\n")
    assert compare() == [f"off_by_one: {part} is not what version 1 says"]


def test_a_stored_specification_cannot_be_edited(small):
    file = specification.freeze(small, Suite.read(small), None)
    data = json.loads(file.read_text("utf-8"))
    data["tasks"][0]["prompt"] += " Hint."
    file.write_text(json.dumps(data), "utf-8")
    assert specification.load(small, 1).verify() == [
        "off_by_one: the stored specification was altered"
    ]
    data["fingerprints"]["off_by_one"] = specification.load(small, 1).tasks[0].fingerprint
    file.write_text(json.dumps(data), "utf-8")
    assert "fingerprint of the suite" in specification.load(small, 1).verify()[0]


def test_an_amendment_changes_exactly_one_place(tmp_path):
    def graded(old):
        change = Amendment(
            file="test_grading.py", old=old, new="# gone", basis="internal", reason="r"
        )
        task = Task(name="off_by_one", prompt="p", check=["c"], amendments=[change])
        target = tmp_path / str(len(list(tmp_path.iterdir())))
        target.mkdir()
        Material(task, SUITES / "basics", None).grade(target)
        return (target / "test_grading.py").read_text("utf-8")

    assert "# gone" in graded("import unittest")
    with pytest.raises(RuntimeError, match="fits 0 places"):
        graded("not there")
    with pytest.raises(RuntimeError, match=r"fits \d+ places"):
        graded("self")


def test_a_snapshot_does_not_contain_what_came_later(tmp_path):
    """Neither the solution nor any history, even if someone looks for it."""
    clone = tmp_path / "clones" / "project"
    shutil.copytree(SUITES / "basics" / "off_by_one" / "repo", clone)
    git = ["git", "-c", "user.name=t", "-c", "user.email=t@localhost"]

    def run(*args, cwd=clone):
        done = subprocess.run([*git, *args], cwd=cwd, capture_output=True, text=True)
        return done.returncode, done.stdout.strip()

    run("init", "-q")
    run("add", ".")
    run("commit", "-qm", "Before")
    (clone / "pages.py").write_text("SOLUTION = 1\n")
    (clone / "hidden.py").write_text("HIDDEN = 1\n")
    run("add", ".")
    run("commit", "-qm", "After")
    run("tag", "later")
    head = run("rev-parse", "HEAD")[1]
    source = Source(repository="project", commit=head, tests=["hidden.py"])
    task = Task(name="t", prompt="p", check=["c"], source=source)
    material = Material(task, tmp_path, tmp_path / "clones")
    repo = tmp_path / "repo"
    create_repository(material, repo)

    assert run("rev-list", "--all", "--count", cwd=repo)[1] == "1"
    assert run("tag", cwd=repo)[1] == "" and run("remote", cwd=repo)[1] == ""
    for revision in (head, f"{head}^", "later"):
        assert run("cat-file", "-e", revision, cwd=repo)[0] != 0
    assert not (repo / ".git" / "objects" / "info" / "alternates").exists()
    objects = run("cat-file", "--batch-all-objects", "--batch-check=%(objectname)", cwd=repo)[1]
    for name in objects.split():
        content = run("cat-file", "-p", name, cwd=repo)[1]
        assert "SOLUTION" not in content and "HIDDEN" not in content
    spec = specification.specify(task, tmp_path, tmp_path / "clones")
    found = specification.manifest(repo, leave_out=(".git",))
    assert specification.sha256(specification.canonical(found)) == spec.baseline["snapshot"]


def test_results_belong_to_the_version_they_were_obtained_with(tmp_path, monkeypatch, capsys):
    """Old records say nothing about versions, and stay as they are."""
    old, new, current = specification.versions(SUITES / "history")
    common = {"router": "r", "router_build": "b", "platform": "p", "started": "s"}
    first = bench.Conditions(suite="history", suite_hash=old.suite_hash, **common)
    later = bench.Conditions(
        format=3, benchmark_id="n", suite="history", suite_hash="h", suite_version=2,
        specification=new.fingerprint, **common,
    )  # fmt: skip
    assert (first.version, later.version) == (1, 2)
    assert first.comparable != later.comparable
    assert later.model_copy(update={"isolation": "container"}).comparable != later.comparable

    def record(name, conditions):
        attempt = bench.Attempt(
            format=3, attempt_id=name, benchmark_id=conditions.benchmark_id, task="exact_numbers",
            variant="direct:x", state="completed", seconds=1, sessions=1,
        )  # fmt: skip
        file = tmp_path / f"{name}.jsonl"
        file.write_text(f"{conditions.model_dump_json()}\n{attempt.model_dump_json()}\n", "utf-8")
        return file

    files = [record("old", first), record("new", later)]
    text = bench.report(files)
    assert "history version 1" in text and "history version 2" in text
    assert "version 1 belong to an earlier benchmark" in text and new.note in text
    assert "version 2 belong to an earlier benchmark" in text and current.note in text
    assert "version 3 belong" not in text
    with pytest.raises(ValueError, match="different conditions"):
        bench.report(files, together=True)

    # Nothing is added to a file with results of another version.
    before = files[0].read_bytes()
    line = ["router-bench", "run", str(SUITES / "history"), "replay:nothing",
            "--task", "exact_numbers", "--router", "git", "--output", str(files[0])]  # fmt: skip
    monkeypatch.setattr("sys.argv", line)
    with pytest.raises(SystemExit):
        bench.main()
    assert "another version of the benchmark" in capsys.readouterr().err
    assert files[0].read_bytes() == before
