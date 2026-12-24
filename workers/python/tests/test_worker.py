import json
import subprocess
import sys
from contextlib import contextmanager
from pathlib import Path

import pytest

from agent_router.repo_map import definitions, words


@contextmanager
def worker():
    process = subprocess.Popen(
        [sys.executable, "-m", "agent_router.repo_map"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, encoding="utf-8",
    )  # fmt: skip
    try:
        yield process
        process.stdin.close()
        assert process.wait(10) == 0
    finally:
        process.kill()


def send(process, **message):
    process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
    process.stdin.flush()


def receive(process):
    return json.loads(process.stdout.readline())


@pytest.fixture
def repo(tmp_path: Path) -> Path:
    (tmp_path / "zebra.py").write_text("class Stripe: pass\n", "utf-8")
    (tmp_path / "prices.ts").write_text("export function parsePrice() {}\n", "utf-8")
    (tmp_path / ".env").write_text("SECRET=1\n", "utf-8")
    for args in (["init", "-q"], ["add", "."]):
        subprocess.run(["git", *args], cwd=tmp_path, check=True)
    return tmp_path


def run_params(repo):
    return {"agent": "repo-map", "prompt": "Fix the price", "cwd": str(repo),
            "access": "read_only", "options": {}, "network": False, "futureField": 1}  # fmt: skip


def test_a_run_reports_files_and_respects_refusals(repo):
    with worker() as w:
        send(w, id=1, method="initialize", params={"protocolVersion": 1, "options": {}})
        hello = receive(w)["result"]
        assert hello["protocolVersion"] == 1 and hello["agents"][0]["available"]
        send(w, id=2, method="agent/run", params=run_params(repo))
        while (message := receive(w)).get("id") != 2 or "method" in message:
            if message["method"] == "permission/request":
                allowed = message["params"].get("path") != ".env"
                send(w, id=message["id"], result={"allowed": allowed, "reason": "secret"})
        text = message["result"]["text"]
        assert "error" not in message["result"]
        assert text.index("prices.ts: parsePrice") < text.index("zebra.py: Stripe")
        assert ".env" not in text


def test_cancelling_and_mistakes_are_answered(repo):
    with worker() as w:
        w.stdin.write("not json\n")
        send(w, id=1, method="nonsense")
        assert receive(w)["error"]["code"] == -32601
        send(w, id=2, method="agent/run", params={"agent": "repo-map"})
        assert receive(w)["error"]["code"] == -32602
        send(w, id=3, method="agent/run", params=run_params(repo))
        assert receive(w)["method"] == "permission/request"
        send(w, method="agent/cancel")
        assert receive(w)["result"]["error"]["kind"] == "cancelled"


def test_definitions_are_found_per_language():
    assert definitions("a.py", "async def one(): pass\nclass Two: pass") == ["one", "Two"]
    assert definitions("a.py", "def broken(") == []
    assert definitions("a.rs", "pub(crate) async fn go() {}\nstruct S;") == ["go", "S"]
    assert definitions("a.txt", "class No") == []
    assert "duration" in words("parseDuration")
