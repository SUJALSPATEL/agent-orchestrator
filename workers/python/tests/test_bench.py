import json
import os
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

import pytest

from agent_router import bench

SUITES = Path(__file__).parent.parent / "suites"
SUITE = SUITES / "basics"


@pytest.mark.parametrize("folder", sorted(SUITES.iterdir()), ids=lambda f: f.name)
def test_every_task_can_be_solved_but_is_not_solved_yet(folder, tmp_path):
    suite = bench.Suite.model_validate(tomllib.loads((folder / "suite.toml").read_text("utf-8")))
    for task in suite.tasks:
        target = tmp_path / task.name
        shutil.copytree(folder / task.name / "repo", target)
        shutil.copytree(folder / task.name / "grading", target, dirs_exist_ok=True)
        check = bench.with_python(task.check)
        # Files of the same size and second would be taken for the compiled ones.
        env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
        assert subprocess.run(check, cwd=target, env=env, capture_output=True).returncode != 0
        shutil.copytree(folder / task.name / "solution", target, dirs_exist_ok=True)
        done = subprocess.run(check, cwd=target, env=env, capture_output=True, text=True)
        assert done.returncode == 0, done.stderr


@pytest.mark.parametrize(("divisor", "passed"), [("-(-items // page_size)", True), ("1", False)])
def test_an_attempt_is_graded_by_hidden_checks(monkeypatch, divisor, passed):
    real = bench.command

    def fake(args, cwd, env=None, timeout=120):
        if args[0] != "router":
            return real(args, cwd, env, timeout)
        if "stats" in args:
            row = {"reported_usd": 0.5, "estimated_usd": 0, "unpriced_steps": 1,
                   "steps": 2, "input_tokens": 10, "output_tokens": 1}  # fmt: skip
            return subprocess.CompletedProcess(args, 0, json.dumps({"by_provider": [row]}), "")
        if "approve" not in args:
            waiting = {"state": "awaiting_plan_approval", "id": "r1"}
            return subprocess.CompletedProcess(args, 0, json.dumps(waiting), "")
        assert not (cwd / "test_grading.py").exists()
        (cwd / "pages.py").write_text(f"def page_count(items, page_size): return {divisor}\n")
        run = {"state": "awaiting_final_approval", "workspace": {"worktree": str(cwd)},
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
    options, env = bench.prepare("router", task, bench.Variant.parse("direct:a"), tmp_path)
    assert options == ["--profile", "bench-direct", "--agent", "a"]
    used = tomllib.loads((Path(env["ROUTER_CONFIG_DIR"]) / "config.toml").read_text("utf-8"))
    assert used["verify"]["commands"] == [[sys.executable, "-m", "unittest"]]
    assert used["agents"]["a"]["enabled"] and used["profiles"]["bench-direct"]["max_repairs"] == 0
