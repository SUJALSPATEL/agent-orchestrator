import json
import shutil
import subprocess
import sys
import tomllib
from contextlib import contextmanager
from pathlib import Path

import pytest

from agent_router import bench, readiness
from agent_router.suite import Source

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
    source = Source(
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


GOOD = {"status": "passed", "original_tests_pass": True, "regressed": False, "integrity": "intact"}


def step(number, agent="codex", role="implementer", cost=None, **more):
    usage = {"input_tokens": 100, "cached_tokens": 40, "output_tokens": 7}
    return {
        "id": f"s{number}", "run_id": "r1", "session_id": "thread", "role": role, "agent": agent,
        "agent_version": "1", "provider": "openai", "model": "m", "status": "succeeded",
        "started_at": "2027-01-01T00:00:00Z", "duration_ms": 1500, "usage": usage,
        "cost": cost or {"kind": "subscription"}, **more,
    }  # fmt: skip


@pytest.fixture
def attempted(monkeypatch, tmp_path):
    """One attempt with a stand-in for the router, which itself costs nothing."""
    real = bench.command

    def attempt(verification=GOOD, divisor="-(-items // page_size)", steps=None, approves=True):
        used, state = [], ["awaiting_final_approval"]
        steps = steps or [step(1), step(2, role="debugger")]

        def fake(args, cwd, env=None, timeout=120):
            if args[0] != "router":
                assert not any("SECRET" in name for name in env or {}), "graded with secrets"
                return real(args, cwd, env, timeout)

            def answer(value, code=0):
                return subprocess.CompletedProcess(args, code, json.dumps(value), "")

            run = {"state": state[0], "id": "r1", "workspace": {"worktree": str(cwd)},
                   "verification": verification}  # fmt: skip
            if "quota" in args:
                used.append(len(used) * 2.5)
                return answer({"windows": [
                    {"account": "codex", "window": "week", "used_percent": used[-1],
                     "resets_at": "2027-01-01T00:00:00Z"}]})  # fmt: skip
            if "runs" in args:
                return answer([{"id": "r1"}])
            if "inspect" in args:
                return answer({"run": run, "steps": steps})
            if "diff" in args:
                return answer({"diff": "the change"})
            if "--json" not in args:
                if approves:
                    state[0] = "completed"
                    return answer("")
                return subprocess.CompletedProcess(args, 1, "", "\x1b[31merror\x1b[0m: it is open")
            if "approve" not in args:
                return answer({"state": "awaiting_plan_approval", "id": "r1"})
            assert not (cwd / "test_grading.py").exists()
            text = f"def page_count(items, page_size): return {divisor}\n"
            (cwd / "pages.py").write_text(text)
            return subprocess.CompletedProcess(args, 0, '{"type":"note"}\n' + json.dumps(run), "")

        @contextmanager
        def stage(router, folder, suite, task, variant, *_):
            """Without a container. What decides about those has tests of its own."""
            with bench.scratch_directory() as temp:
                material = bench.Material(task, folder, None)
                bench.create_repository(material, temp / "repo")
                checks = [{"name": name, "status": "passed"} for name in readiness.CONDITIONS]
                gate = readiness.Readiness.model_validate({"checks": checks})
                yield bench.Stage(temp, temp / "repo", material, [], {}, None, None, gate)

        monkeypatch.setattr(bench, "stage", stage)
        monkeypatch.setattr(bench, "command", fake)
        monkeypatch.setenv("MY_SECRET", "x")
        task = bench.Task(
            name="off_by_one", prompt="x", check=["{python}", "-m", "unittest", "test_grading"]
        )
        variant = bench.Variant.parse("agent:x")
        kept = tmp_path / "evidence"
        return bench.attempt(
            "router",
            SUITE,
            bench.Suite.read(SUITE),
            task,
            variant,
            5,
            benchmark_id="b1",
            evidence=kept,
        )

    return attempt


def test_an_accepted_change_needs_every_kind_of_evidence(attempted, tmp_path):
    good = attempted()
    assert good.accepted and good.missing() == []
    assert (good.approval, good.integrated, good.state) == ("automatic", True, "completed")
    assert good.human_approved is None, "a program is no person"
    folder = tmp_path / "evidence" / good.attempt_id
    assert (folder / "change.diff").read_text() == "the change"
    assert (
        json.loads((folder / "run.json").read_text())["steps"] and (folder / "hidden.txt").exists()
    )

    wrong = attempted(divisor="1")
    assert wrong.misjudged and not wrong.accepted and wrong.integrated
    assert wrong.missing() == ["hidden tests fail"]
    failed = attempted(steps=[step(1), step(2, role="debugger", status="failed")])
    assert failed.missing() == ["the agent failed"]


@pytest.mark.parametrize(
    "verdict",
    [
        {**GOOD, "status": "inconclusive"},
        {**GOOD, "status": "compromised", "integrity": "altered"},
        {**GOOD, "status": "flaky"},
        {**GOOD, "status": "unverified"},
        # The status alone is not enough either.
        {**GOOD, "original_tests_pass": None},
        {**GOOD, "original_tests_pass": False},
        {**GOOD, "regressed": True},
        {**GOOD, "regressed": None},
        {**GOOD, "integrity": "altered"},
        {**GOOD, "integrity": "unknown"},
        {"status": "passed"},
        {},
    ],
)
def test_hidden_tests_do_not_override_an_open_verification(attempted, verdict):
    for approves in (True, False):
        result = attempted(verdict, approves=approves)
        assert result.hidden_tests_pass is True
        assert not result.accepted and not result.conclusive
        assert "verification is not conclusive" in result.missing()[0]
        assert "| agent:x | 0/1 | 1/1 |" in bench.summary([result])
    assert (result.approval, result.integrated) == ("refused", False)
    assert result.note == "held back: error: it is open"


def test_inherited_failures_are_not_held_against_a_change(attempted):
    result = attempted({**GOOD, "status": "pre_existing_failures", "remaining_failures": ["old"]})
    assert result.accepted and result.remaining_failures == ["old"] and not result.new_failures


def test_every_session_is_accounted_for_by_itself(attempted):
    priced = {"kind": "estimated", "usd": 0.5}
    charged = {"kind": "reported", "usd": 0.25}
    result = attempted(
        steps=[
            step(1),
            step(2, "claude", "reviewer", priced, provider="anthropic", model="c"),
            step(3, role="debugger", model=None),
            step(4, "api", "reviewer", charged),
        ]
    )
    assert [
        (s.id, s.agent, s.provider, s.model, s.cost_kind, s.cost_usd) for s in result.usage
    ] == [
        ("s1", "codex", "openai", "m", "subscription", None),
        ("s2", "claude", "anthropic", "c", "estimated", 0.5),
        ("s3", "codex", "openai", None, "subscription", None),
        ("s4", "api", "openai", "m", "reported", 0.25),
    ]
    assert (result.sessions, result.repairs, result.unpriced_steps) == (4, 1, 2)
    assert (result.input_tokens, result.cached_tokens, result.output_tokens) == (400, 160, 28)
    assert (result.reported_usd, result.estimated_usd) == (0.25, 0.5)
    assert "codex 1 (model not reported)" in result.models
    # Known for the account of Codex only, and not for one of its sessions.
    assert result.quota == {"codex week": 2.5}
    assert result.quota_unobserved == ["api", "claude"]
    assert not any("quota" in name for name in bench.Session.model_fields)
    text = bench.summary([result])
    assert "$0.2500 charged + $0.5000 estimated + unknown for 2 of 4 sessions" in text
    assert "| 4 | 400 | 160 | 28 |" in text
    assert "2.5% of codex week, unknown for api, unknown for claude" in text
    assert bench.Attempt.model_validate_json(result.model_dump_json()) == result


def test_what_is_not_known_is_not_zero(attempted):
    result = attempted(steps=[step(1, usage={}, cost={"kind": "unknown"})])
    assert result.input_tokens is None and result.reported_usd is None
    assert result.estimated_usd is None and result.unpriced_steps == 1
    text = bench.summary([result])
    assert "not reported | not reported | not reported | unknown for 1 of 1 sessions" in text
    assert "$0" not in text


def test_a_window_that_started_anew_says_nothing():
    before = {"a week": (90.0, "2027-01-01T00:00"), "b week": (10.0, "2027-01-01T00:00")}
    after = {"a week": (3.0, "2027-01-08T00:00"), "b week": (12.0, "2027-01-01T00:00:01")}
    assert bench.used(before, after) == {"b week": 2.0}


def result(variant, passed, usd=1.0, unpriced=0, **more):
    return bench.Attempt(
        format=2, task="t", variant=variant, hidden_tests_pass=passed, state="s", seconds=1,
        reported_usd=usd, unpriced_steps=unpriced, sessions=1, **more,
    )  # fmt: skip


def test_failures_are_part_of_the_price_and_small_samples_prove_nothing():
    cheap = [result("cheap", passed) for passed in (True, False, False, False)]
    strong = [result("strong", True, usd=2.0) for _ in range(4)]
    text = bench.summary(cheap + strong)
    assert "| cheap | 0/4 | 1/4 | 5% to 70% |" in text and "| $4.0000 charged |" in text
    assert "| strong | 0/4 | 4/4 | 51% to 100% |" in text and "| $2.0000 charged |" in text
    assert "do not show" in text
    assert "more than chance" in bench.summary(cheap * 10 + strong * 10)
    assert "| unknown for 1 of 1 sessions |" in bench.summary([result("x", True, None, 1)])
    assert "no such result" in bench.summary([result("x", False)])
    assert "1/2, 1 unknown" in bench.summary([result("x", p) for p in (True, False, None)])
    idle = result("x", False).model_copy(update={"sessions": 0})
    text = bench.summary([idle, result("x", True)])
    assert "| x | 0/1 | 1/1 |" in text and "Not counted: 1 attempts of x" in text


def test_invocations_are_told_apart(tmp_path):
    def saved(name, digest, build="1"):
        conditions = bench.Conditions(
            format=2, benchmark_id=name, suite="s", suite_hash=digest, router="r 1",
            router_build=build, platform="p", started="now",
        )  # fmt: skip
        file = tmp_path / name
        attempt = result("a", True, benchmark_id=name, attempt_id=f"of {name}")
        file.write_text(conditions.model_dump_json() + "\n" + attempt.model_dump_json() + "\n")
        return file

    first, second, other = saved("1", "same"), saved("2", "same"), saved("3", "other")
    text = bench.report([first, second, first])
    assert (
        text.count("| a | 0/1 | 1/1 |") == 2 and "Benchmark 1," in text and "Benchmark 2," in text
    )
    assert "| a | 0/2 | 2/2 |" in bench.report([first, second, first], together=True)
    for different in (other, saved("4", "same", "another build")):
        with pytest.raises(ValueError, match="different conditions"):
            bench.report([first, different], together=True)
        assert bench.report([first, different]).count("1/1") == 2
    # Two that wrote to one file at the same time.
    lines = [f.read_text().splitlines() for f in (first, second)]
    (tmp_path / "both").write_text("\n".join([lines[0][0], lines[1][0], lines[0][1], lines[1][1]]))
    groups = bench.read_results([tmp_path / "both"])
    assert [(c.benchmark_id, [a.attempt_id for a in group]) for c, group in groups] == [
        ("1", ["of 1"]),
        ("2", ["of 2"]),
    ]


def test_records_of_the_first_version_stay_readable_and_claim_nothing_new(tmp_path):
    shared = '"suite":"s","suite_hash":"h","router":"r","platform":"p"'
    conditions = '{"kind":"conditions",' + shared + ',"started":"%s"}'
    old = {
        "task": "t", "variant": "v", "passed": True, "state": "awaiting_final_approval",
        "seconds": 1.0, "reported_usd": 0.0, "estimated_usd": 0.0, "unpriced_steps": 2,
        "sessions": 2, "input_tokens": 579065, "output_tokens": 6784,
        "verification": "inconclusive", "integrated": False, "regressions": 0,
        "models": ["claude 2 c", "codex 1"], "quota": {"codex 30_day": 1.0}, "note": "held back",
    }  # fmt: skip
    lines = [conditions % "first", json.dumps({**old, "passed": False})]
    lines += [conditions % "second", json.dumps(old)]
    file = tmp_path / "old.jsonl"
    file.write_text("\n".join(lines))
    before = file.read_bytes()
    (_, [wrong]), (_, [right]) = bench.read_results([file])
    assert (wrong.hidden_tests_pass, right.hidden_tests_pass) == (False, True)
    assert right.reported_usd is None and right.estimated_usd is None, "not known to be free"
    assert right.quota_unobserved == ["claude"]
    assert (right.approval, right.usage, right.cached_tokens) == ("refused", [], None)
    assert right.original_tests_pass is right.regressed is right.integrity is None
    assert right.agent_reported_success is None and not right.accepted
    failed = bench.Attempt.model_validate({**old, "passed": False, "state": "failed"})
    assert failed.hidden_tests_pass is None, "it was never graded"
    text = bench.report([file])
    assert "started first" in text and "started second" in text and "first version" in text
    assert "| unknown for 2 of 2 sessions |" in text
    assert file.read_bytes() == before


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
