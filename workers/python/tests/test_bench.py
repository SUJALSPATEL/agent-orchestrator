import json
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

import pytest

from agent_router import bench

SUITES = Path(__file__).parent.parent / "suites"
SUITE = SUITES / "basics"


def suites():
    for folder in sorted(SUITES.iterdir()):
        for task in bench.Suite.read(folder).tasks:
            if task.source is None:
                yield pytest.param(folder, task, id=f"{folder.name}-{task.name}")


@pytest.mark.parametrize(("folder", "task"), list(suites()))
def test_every_task_can_be_solved_but_is_not_solved_yet(folder, task):
    assert bench.examine(task, folder, None) == ""


def test_a_commit_becomes_a_task_that_does_not_reveal_it(tmp_path):
    clone = tmp_path / "clones" / "project"
    shutil.copytree(SUITE / "off_by_one" / "repo", clone)
    git = ["git", "-c", "user.name=t", "-c", "user.email=t@localhost"]

    def commit(message):
        for args in (["add", "."], ["commit", "-qm", message]):
            subprocess.run([*git, *args], cwd=clone, check=True)

    subprocess.run([*git, "init", "-q"], cwd=clone, check=True)
    (clone / ".gitignore").write_text("installed/\n")
    commit("Before")
    for part in ("solution", "grading"):
        # With new times: git takes files of the same size and time to be the same.
        shutil.copytree(
            SUITE / "off_by_one" / part, clone, dirs_exist_ok=True, copy_function=shutil.copyfile
        )
    commit("The solution")
    (clone / "installed").mkdir()
    (clone / "installed" / "package").write_text("x")
    head = subprocess.run(
        [*git, "rev-parse", "HEAD"], cwd=clone, check=True, capture_output=True, text=True
    )
    source = bench.Source(
        repository="project", commit=head.stdout.strip(), tests=["test_grading.py"],
        dependencies=["installed"],
    )  # fmt: skip
    task = bench.Task(
        name="t", prompt="p", source=source, check=["{python}", "-m", "unittest", "test_grading"]
    )
    assert bench.examine(task, tmp_path, tmp_path / "clones") == ""
    material = bench.Material(task, tmp_path, tmp_path / "clones")
    repo = tmp_path / "repo"
    bench.create_repository(material, repo)
    assert not (repo / "test_grading.py").exists()
    log = subprocess.run([*git, "log", "--all", "--format=%s"], cwd=repo, capture_output=True)
    assert log.stdout.split() == [b"Start"]
    material.solve(tmp_path / "solved")
    assert (tmp_path / "solved" / "pages.py").read_bytes() == (clone / "pages.py").read_bytes()
    material.grade(repo)
    assert (repo / "installed" / "package").is_file()
    with pytest.raises(RuntimeError, match="--sources"):
        bench.Material(task, tmp_path, None)


@pytest.mark.parametrize(("divisor", "passed"), [("-(-items // page_size)", True), ("1", False)])
def test_an_attempt_is_graded_by_hidden_checks(monkeypatch, divisor, passed):
    real, used = bench.command, []

    def fake(args, cwd, env=None, timeout=120):
        if args[0] != "router":
            return real(args, cwd, env, timeout)
        if "quota" in args:
            used.append(len(used) * 2.5)
            window = {"account": "x", "window": "week", "used_percent": used[-1],
                      "resets_at": "2027-01-01T00:00:00Z"}  # fmt: skip
            return subprocess.CompletedProcess(args, 0, json.dumps({"windows": [window]}), "")
        if "inspect" in args:
            step = {"role": "debugger", "agent": "x", "agent_version": "1", "model": "m"}
            return subprocess.CompletedProcess(args, 0, json.dumps({"steps": [step]}), "")
        if "stats" in args:
            row = {"reported_usd": 0.5, "estimated_usd": 0, "unpriced_steps": 1,
                   "steps": 2, "input_tokens": 10, "output_tokens": 1}  # fmt: skip
            return subprocess.CompletedProcess(args, 0, json.dumps({"by_provider": [row]}), "")
        if "approve" not in args:
            waiting = {"state": "awaiting_plan_approval", "id": "r1"}
            return subprocess.CompletedProcess(args, 0, json.dumps(waiting), "")
        if "--json" not in args:
            return subprocess.CompletedProcess(args, 0, "", "")
        assert not (cwd / "test_grading.py").exists()
        (cwd / "pages.py").write_text(f"def page_count(items, page_size): return {divisor}\n")
        run = {"state": "awaiting_final_approval", "id": "r1", "workspace": {"worktree": str(cwd)},
               "verification": {"status": "passed"}}  # fmt: skip
        return subprocess.CompletedProcess(args, 0, '{"type":"note"}\n' + json.dumps(run), "")

    monkeypatch.setattr(bench, "command", fake)
    task = bench.Task(
        name="off_by_one", prompt="x", check=["{python}", "-m", "unittest", "test_grading"]
    )
    result = bench.attempt("router", SUITE, task, bench.Variant.parse("agent:x"), 5)
    assert (result.passed, result.reported_usd, result.unpriced_steps) == (passed, 0.5, 1)
    assert f"| agent:x | {int(passed)}/1 |" in bench.summary([result])
    assert result.misjudged != passed and result.sessions == 2
    assert result.integrated and result.repairs == 1 and result.models == ["x 1 m"]
    assert result.quota == {"x week": 2.5}
    assert "2.5% of x week" in bench.summary([result])


def test_a_window_that_started_anew_says_nothing():
    before = {"a week": (90.0, "2027-01-01T00:00"), "b week": (10.0, "2027-01-01T00:00")}
    after = {"a week": (3.0, "2027-01-08T00:00"), "b week": (12.0, "2027-01-01T00:00:01")}
    assert bench.used(before, after) == {"b week": 2.0}


def result(variant, passed, usd=1.0, unpriced=0):
    return bench.Attempt(
        task="t", variant=variant, passed=passed, state="s", seconds=1, reported_usd=usd,
        estimated_usd=0, unpriced_steps=unpriced, sessions=1,
    )  # fmt: skip


def test_failures_are_part_of_the_price_and_small_samples_prove_nothing():
    cheap = [result("cheap", passed) for passed in (True, False, False, False)]
    strong = [result("strong", True, usd=2.0) for _ in range(4)]
    text = bench.summary(cheap + strong)
    assert "| cheap | 1/4 | 5% to 70% | $4.0000 | 4.0 |" in text
    assert "| strong | 4/4 | 51% to 100% | $2.0000 |" in text
    assert "do not show" in text
    assert "more than chance" in bench.summary(cheap * 10 + strong * 10)
    assert "| unknown (1 steps without a price) |" in bench.summary([result("x", True, 0, 1)])
    assert "no correct result" in bench.summary([result("x", False)])
    idle = result("x", False).model_copy(update={"sessions": 0})
    text = bench.summary([idle, result("x", True)])
    assert "| x | 1/1 |" in text and "Not counted: 1 attempts of x" in text


def test_only_comparable_results_are_reported_together(tmp_path):
    def saved(name, digest):
        conditions = bench.Conditions(
            suite="s", suite_hash=digest, router="r 1", platform="p", started="now"
        )
        file = tmp_path / name
        file.write_text(conditions.model_dump_json() + "\n" + result("a", True).model_dump_json())
        return file

    first, second, other = saved("1", "same"), saved("2", "same"), saved("3", "other")
    assert "| a | 2/2 |" in bench.report([first, second])
    with pytest.raises(ValueError, match="different conditions"):
        bench.report([first, other])


def test_a_variant_gets_its_own_configuration(tmp_path, monkeypatch):
    own = tmp_path / "own.toml"
    own.write_text('[verify]\ncommands = [["x"]]\n[agents.a]\nenabled = true\n')

    def router(args, cwd, env=None, timeout=120):
        assert env["ROUTER_DATA_DIR"] == str(tmp_path / "data"), "not the user's database"
        return subprocess.CompletedProcess(args, 0, f"Configuration: {own}\n", "")

    monkeypatch.setattr(bench, "command", router)
    task = bench.Task(name="t", prompt="p", check=["c"], visible=[["{python}", "-m", "unittest"]])
    material = bench.Material(task, tmp_path, None)
    variant = bench.Variant.parse("direct:a")
    options, env = bench.prepare("router", task, variant, tmp_path, material)
    assert options == ["--profile", "bench-direct", "--agent", "a"]
    used = tomllib.loads((Path(env["ROUTER_CONFIG_DIR"]) / "config.toml").read_text("utf-8"))
    assert used["verify"]["commands"] == [[sys.executable, "-m", "unittest"]]
    assert used["agents"]["a"]["enabled"] and used["profiles"]["bench-direct"]["max_repairs"] == 0
