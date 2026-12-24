"""The worker side of the protocol. Subclass `Agent` and pass it to `serve`."""

import asyncio
import json
import sys
from abc import ABC, abstractmethod
from collections.abc import Awaitable, Callable, Coroutine
from typing import Any, Literal

from pydantic import BaseModel, ConfigDict, Field, ValidationError
from pydantic.alias_generators import to_camel

PROTOCOL_VERSION = 1


class Message(BaseModel):
    """Unknown fields are ignored, as the protocol requires."""

    model_config = ConfigDict(alias_generator=to_camel, populate_by_name=True)


class Usage(Message):
    """Leave out what is unknown; never fill in a guess."""

    input_tokens: int | None = None
    output_tokens: int | None = None
    cached_tokens: int | None = None


class Offer(Message):
    id: str
    available: bool
    detail: str
    version: str | None = None
    authenticated: bool | None = None


class RunParams(Message):
    agent: str
    prompt: str
    cwd: str
    access: Literal["read_only", "write"]
    options: dict[str, Any] = Field(default_factory=dict)
    model: str | None = None
    resume_session: str | None = None
    max_cost_usd: float | None = None
    network: bool = False


class Failure(Message):
    kind: Literal["auth", "budget", "cancelled", "unavailable", "failed"]
    message: str


class Outcome(Message):
    text: str
    error: Failure | None = None
    session_id: str | None = None
    model: str | None = None
    usage: Usage = Field(default_factory=Usage)
    estimated_cost_usd: float | None = None


class Permission(Message):
    allowed: bool
    reason: str = ""


class AgentFailure(Exception):
    """An expected failure, reported to the user as it is."""

    def __init__(self, kind: Literal["auth", "budget", "unavailable", "failed"], message: str):
        super().__init__(message)
        self.kind = kind


class Context:
    """What an agent may do while it runs: report, and ask before acting."""

    def __init__(self, connection: "Connection"):
        self._connection = connection

    def text(self, text: str) -> None:
        self._connection.notify("agent/event", {"type": "text", "text": text})

    def tool(self, name: str, detail: str) -> None:
        self._connection.notify("agent/event", {"type": "tool", "name": name, "detail": detail})

    async def may_read(self, path: str) -> Permission:
        return await self._ask({"action": "read", "path": path})

    async def may_write(self, path: str) -> Permission:
        return await self._ask({"action": "write", "path": path})

    async def may_run(self, command: str) -> Permission:
        return await self._ask({"action": "shell", "command": command})

    async def _ask(self, request: dict[str, str]) -> Permission:
        return Permission.model_validate(await self._connection.call("permission/request", request))


class Agent(ABC):
    id: str

    @abstractmethod
    async def probe(self, options: dict[str, Any]) -> Offer:
        """Whether the agent could run now, without side effects or cost."""

    @abstractmethod
    async def run(self, params: RunParams, context: Context) -> Outcome:
        """Carries out one brief. Cancellation arrives as `asyncio.CancelledError`."""


class Connection:
    def __init__(self, agents: dict[str, Agent], write: Callable[[str], None]):
        self._agents = agents
        self._write = write
        self._pending: dict[int, asyncio.Future[Any]] = {}
        self._next_id = 0
        self._run: asyncio.Task[Outcome] | None = None
        self._tasks: set[asyncio.Task[None]] = set()

    def _send(self, message: dict[str, Any]) -> None:
        self._write(json.dumps({"jsonrpc": "2.0", **message}, ensure_ascii=False) + "\n")

    def notify(self, method: str, params: dict[str, Any]) -> None:
        self._send({"method": method, "params": params})

    async def call(self, method: str, params: dict[str, Any]) -> Any:
        self._next_id += 1
        future = self._pending[self._next_id] = asyncio.get_running_loop().create_future()
        self._send({"id": self._next_id, "method": method, "params": params})
        return await future

    def receive(self, line: str) -> None:
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            message = None
        if not isinstance(message, dict):
            print("ignored a line that is not a JSON-RPC message", file=sys.stderr)
            return
        method, number = message.get("method"), message.get("id")
        if method is None:
            self._answered(number, message)
        elif method == "agent/cancel":
            if self._run:
                self._run.cancel()
        elif number is not None:
            self._spawn(self._respond(number, method, message.get("params") or {}))

    def _answered(self, number: Any, message: dict[str, Any]) -> None:
        future = self._pending.pop(number, None)
        if future is None or future.done():
            return
        if error := message.get("error"):
            future.set_exception(AgentFailure("failed", str(error.get("message", error))))
        else:
            future.set_result(message.get("result"))

    def _spawn(self, work: Coroutine[Any, Any, None]) -> None:
        task = asyncio.create_task(work)
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)

    async def _respond(self, number: Any, method: str, params: dict[str, Any]) -> None:
        methods: dict[str, Callable[[dict[str, Any]], Awaitable[dict[str, Any]]]] = {
            "initialize": self._initialize,
            "agent/run": self._agent_run,
        }
        try:
            if method not in methods:
                error = {"code": -32601, "message": f"unknown method {method}"}
                self._send({"id": number, "error": error})
                return
            self._send({"id": number, "result": await methods[method](params)})
        except (ValidationError, ValueError) as e:
            self._send({"id": number, "error": {"code": -32602, "message": str(e)}})

    async def _initialize(self, params: dict[str, Any]) -> dict[str, Any]:
        options = params.get("options") or {}
        offers = [await agent.probe(options) for agent in self._agents.values()]
        return {
            "protocolVersion": PROTOCOL_VERSION,
            "worker": {"name": "agent-router-python", "version": "0.1.0"},
            "agents": [offer.model_dump(by_alias=True) for offer in offers],
        }

    async def _agent_run(self, raw: dict[str, Any]) -> dict[str, Any]:
        params = RunParams.model_validate(raw)
        agent = self._agents.get(params.agent)
        if agent is None:
            raise ValueError(f"unknown agent {params.agent}")
        if self._run is not None:
            raise ValueError("a worker process serves one run")
        self._run = asyncio.create_task(agent.run(params, Context(self)))
        # Waiting does not propagate the run's own cancellation to this task.
        await asyncio.wait([self._run])
        if self._run.cancelled():
            outcome = Outcome(text="", error=Failure(kind="cancelled", message="cancelled"))
        elif (error := self._run.exception()) is not None:
            kind = error.kind if isinstance(error, AgentFailure) else "failed"
            message = str(error) or type(error).__name__
            outcome = Outcome(text="", error=Failure(kind=kind, message=message))
        else:
            outcome = self._run.result()
        return outcome.model_dump(by_alias=True, exclude_none=True)


async def _serve(agents: dict[str, Agent]) -> None:
    # The protocol is UTF-8 on every platform, whatever the console uses.
    out = sys.stdout.buffer

    def write(line: str) -> None:
        out.write(line.encode())
        out.flush()

    connection = Connection(agents, write)
    # A thread, because Windows cannot read pipes asynchronously on every loop.
    while line := await asyncio.to_thread(sys.stdin.buffer.readline):
        connection.receive(line.decode(errors="replace"))


def serve(*agents: Agent) -> None:
    """Serves the agents over standard input and output until the input closes."""
    asyncio.run(_serve({agent.id: agent for agent in agents}))
