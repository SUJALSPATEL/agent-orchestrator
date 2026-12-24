"""`repo-map`: an explorer that lists files and definitions without any model.

It is free, offline and deterministic, and doubles as an example of an agent.
"""

import ast
import asyncio
import re
from collections import Counter
from pathlib import Path, PurePosixPath
from typing import Any

from .worker import Agent, AgentFailure, Context, Offer, Outcome, RunParams, Usage, serve

MAX_FILES = 400
MAX_BYTES = 200_000
DEFINITIONS = {
    ".rs": r"^\s*(?:pub(?:\([^)]*\))? )?(?:async )?(?:fn|struct|enum|trait|mod) (\w+)",
    ".go": r"^(?:func(?: \([^)]*\))?|type) (\w+)",
    **dict.fromkeys(
        (".js", ".jsx", ".ts", ".tsx", ".mjs"),
        r"^(?:export )?(?:default )?(?:async )?(?:function|class|interface|type|const) (\w+)",
    ),
}
WORD = re.compile(r"[a-z]{3,}")


def words(text: str) -> set[str]:
    """Words of prose and identifiers: `parseDuration` contains `duration`."""
    split = re.sub(r"([a-z0-9])([A-Z])", r"\1 \2", text)
    return set(WORD.findall(split.lower()))


def definitions(path: str, source: str) -> list[str]:
    suffix = PurePosixPath(path).suffix
    if suffix == ".py":
        try:
            tree = ast.parse(source)
        except (SyntaxError, ValueError):
            return []
        kinds = (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)
        return [node.name for node in ast.walk(tree) if isinstance(node, kinds)]
    pattern = DEFINITIONS.get(suffix)
    return re.findall(pattern, source, re.MULTILINE) if pattern else []


def render(task: str, files: dict[str, list[str]], total: int) -> str:
    wanted = words(task)

    def score(item: tuple[str, list[str]]) -> tuple[int, str]:
        path, names = item
        return (-3 * len(wanted & words(path)) - len(wanted & words(" ".join(names))), path)

    ranked = sorted(files.items(), key=score)
    kinds = Counter(PurePosixPath(path).suffix or "(none)" for path in files)
    lines = [
        f"{total} tracked files; {len(files)} examined. "
        + ", ".join(f"{count} {kind}" for kind, count in kinds.most_common(6)),
        "",
        "Files, those sharing most words with the task first:",
    ]
    for path, names in ranked[:60]:
        shown = ", ".join(names[:12]) + (", ..." if len(names) > 12 else "")
        lines.append(f"- {path}" + (f": {shown}" if names else ""))
    return "\n".join(lines)


class RepoMap(Agent):
    id = "repo-map"

    async def probe(self, options: dict[str, Any]) -> Offer:
        return Offer(id=self.id, available=True, version="1", detail="Works offline, no account")

    async def run(self, params: RunParams, context: Context) -> Outcome:
        root = Path(params.cwd)
        command = "git ls-files -z"
        answer = await context.may_run(command)
        if not answer.allowed:
            raise AgentFailure("failed", f"listing files was denied: {answer.reason}")
        context.tool("shell", command)
        process = await asyncio.create_subprocess_exec(
            *command.split(),
            cwd=root,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        listing, problem = await process.communicate()
        if process.returncode != 0:
            raise AgentFailure("failed", problem.decode(errors="replace").strip())
        paths = [p for p in listing.decode(errors="replace").split("\0") if p]
        files: dict[str, list[str]] = {}
        for path in paths[:MAX_FILES]:
            # The host refuses secrets and links that lead out of the workspace.
            if (await context.may_read(path)).allowed:
                files[path] = await asyncio.to_thread(self._definitions, root, path)
        text = render(params.prompt, files, len(paths))
        context.text(text)
        return Outcome(
            text=text, usage=Usage(input_tokens=0, output_tokens=0), estimated_cost_usd=0.0
        )

    @staticmethod
    def _definitions(root: Path, path: str) -> list[str]:
        try:
            with (root / path).open("rb") as file:
                return definitions(path, file.read(MAX_BYTES).decode(errors="replace"))
        except OSError:
            return []


def main() -> None:
    serve(RepoMap())


if __name__ == "__main__":
    main()
