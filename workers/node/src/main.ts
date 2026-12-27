import { claude } from "./claude.ts";
import { codex } from "./codex.ts";
import { PROTOCOL_VERSION, type Agent, type Permission, type RunParams } from "./protocol.ts";
import { Peer } from "./rpc.ts";

// Standard output belongs to the protocol; libraries must not write to it.
console.log = console.info = console.debug = console.error;

const agents: Record<string, Agent> = { claude, codex };
let current: AbortController | undefined;

function lookup(id: unknown): Agent {
  const agent = typeof id === "string" && Object.hasOwn(agents, id) ? agents[id] : undefined;
  if (!agent) throw new Error(`unknown agent '${String(id)}'`);
  return agent;
}

const peer = new Peer(process.stdin, process.stdout, {
  async initialize(params: { protocolVersion?: number; agent?: string; options?: Record<string, unknown> }) {
    // Naming one agent avoids starting the others just to describe them.
    const wanted = params.agent ? [lookup(params.agent)] : Object.values(agents);
    return {
      protocolVersion: PROTOCOL_VERSION,
      worker: { name: "agent-router-node", version: "0.1.0" },
      agents: await Promise.all(wanted.map((agent) => agent.describe(params.options ?? {}))),
    };
  },

  async "agent/quota"(params: { agent?: string; options?: Record<string, unknown> }) {
    return lookup(params.agent).quota(params.options ?? {});
  },

  async "agent/run"(params: RunParams) {
    if (current) throw new Error("this worker is already running an agent");
    const abort = new AbortController();
    current = abort;
    try {
      return await lookup(params.agent).run(params, {
        signal: abort.signal,
        emit: (event) => peer.notify("agent/event", event),
        authorize: (action) => peer.request<Permission>("permission/request", action),
      });
    } finally {
      current = undefined;
    }
  },

  "agent/cancel"() {
    current?.abort();
  },
});

await peer.closed;
current?.abort();
// Agents may leave handles open; the host is gone, so there is nothing to wait for.
setTimeout(() => process.exit(0), 500).unref();
