"""`replay`: puts prepared files in place instead of thinking about the task.

With the known solution it has to succeed, with nothing it has to fail. So it
shows for free whether a benchmark, the router and the grading work together.
"""

import asyncio
import shutil
from pathlib import Path
from typing import Any

from .worker import Agent, AgentFailure, Context, Offer, Outcome, RunParams, Usage, serve


class Replay(Agent):
    id = "replay"

    async def probe(self, options: dict[str, Any]) -> Offer:
        return Offer(id=self.id, available=True, version="1", detail="Copies prepared files")

    async def run(self, params: RunParams, context: Context) -> Outcome:
        prepared = params.options.get("files")
        if not isinstance(prepared, str):
            raise AgentFailure("failed", "options.files has to name a directory")
        source = Path(prepared)
        found = await asyncio.to_thread(lambda: sorted(source.rglob("*")))
        paths = [p.relative_to(source) for p in found if p.is_file()]
        for path in paths:
            answer = await context.may_write(path.as_posix())
            if not answer.allowed:
                raise AgentFailure("failed", f"writing {path} was denied: {answer.reason}")
            context.tool("write", path.as_posix())
            target = Path(params.cwd) / path
            target.parent.mkdir(parents=True, exist_ok=True)
            await asyncio.to_thread(shutil.copyfile, source / path, target)
        return Outcome(
            text=f"Wrote {len(paths)} files.",
            model="replay",
            usage=Usage(input_tokens=0, output_tokens=0),
            estimated_cost_usd=0.0,
        )


def main() -> None:
    serve(Replay())


if __name__ == "__main__":
    main()
