import json
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

import pytest

from agent_router import bench

SUITE = Path(__file__).parent.parent / "suites" / "basics"


def test_the_included_suite_fails_before_any_work_is_done(tmp_path):
    suite = bench.Suite.model_validate(tomllib.loads((SUITE / "suite.toml").read_text("utf-8")))
    for task in suite.tasks:
        target = tmp_path / task.name
        shutil.copytree(SUITE / task.name / "repo", target)
        shutil.copytree(SUITE / task.name / "grading", target, dirs_exist_ok=True)
        args = [sys.executable, *task.check[1:]]
        assert subprocess.run(args, cwd=target, capture_output=True).returncode != 0


@pytest.mark.parametrize(("divisor", "passed"), [("-(-items // page_size)", True), ("1", False)])
def test_an_attempt_is_graded_by_hidden_checks(monkeypatch, divisor, passed):
    real = bench.command

    def fake(args, cwd, env=None, timeout=120):
        if args[0] != "router":
            return real(args, cwd, env, timeout)
        if "stats" in args:
            row = {"reported_usd": 0.5, "estimated_usd": 0, "unpriced_steps": 1}
            return subprocess.CompletedProcess(args, 0, json.dumps({"by_provider": [row]}), "")
        assert not (cwd / "test_grading.py").exists()
        (cwd / "pages.py").write_text(f"def page_count(items, page_size): return {divisor}\n")
        run = {"state": "awaiting_final_approval", "workspace": {"worktree": str(cwd)}}
        return subprocess.CompletedProcess(args, 0, '{"type":"note"}\n' + json.dumps(run), "")

    monkeypatch.setattr(bench, "command", fake)
    task = bench.Task(
        name="off_by_one", prompt="x", check=["{python}", "-m", "unittest", "test_grading"]
    )
    result = bench.attempt("router", SUITE, task, bench.Variant.parse("agent:x"), 5)
    assert (result.passed, result.reported_usd, result.unpriced_steps) == (passed, 0.5, 1)
    assert f"| agent:x | {int(passed)}/1 |" in bench.summary([result])
