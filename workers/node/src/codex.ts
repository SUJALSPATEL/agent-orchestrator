import type { ModelReasoningEffort, ThreadEvent, ThreadItem, ThreadOptions } from "@openai/codex-sdk";
import { bundledCodex, capture, findNpmCodex, findProgram, stringOption } from "./programs.ts";
import type { Agent, AgentOffer, RunContext, RunParams, RunResult } from "./protocol.ts";
import { codexQuota } from "./quota.ts";
import { errorMessage } from "./rpc.ts";

const installHint = "install Codex with `npm install -g @openai/codex`, or set options.executable";

/** `undefined` lets the SDK use the binary that was installed with it. */
function executable(options: Record<string, unknown> | undefined): { path?: string; found: boolean } {
  const configured = stringOption(options, "executable");
  if (configured) return { path: configured, found: true };
  if (bundledCodex()) return { found: true };
  const path = findProgram("codex") ?? findNpmCodex();
  return path ? { path, found: true } : { found: false };
}

/** Codex enforces access with its own sandbox and never asks. */
export function threadOptions(params: RunParams): ThreadOptions {
  const effort = stringOption(params.options, "effort");
  return {
    workingDirectory: params.cwd,
    sandboxMode: params.access === "write" ? "workspace-write" : "read-only",
    approvalPolicy: "never",
    networkAccessEnabled: params.network ?? false,
    // Searching goes through the provider and not through the sandbox.
    ...(params.network ? {} : { webSearchMode: "disabled" as const }),
    ...(params.model ? { model: params.model } : {}),
    ...(effort ? { modelReasoningEffort: effort as ModelReasoningEffort } : {}),
  };
}

/** Accumulates thread events into a result. */
export class CodexRun {
  result: RunResult = { text: "", usage: {} };
  #context: RunContext;
  #completed = false;
  #resumed: boolean;

  constructor(context: RunContext, resumed = false) {
    this.#context = context;
    this.#resumed = resumed;
  }

  handle(event: ThreadEvent): void {
    switch (event.type) {
      case "thread.started":
        this.result.sessionId = event.thread_id;
        this.#context.emit({ type: "session", id: event.thread_id });
        break;
      case "item.started":
        this.#tool(event.item);
        break;
      case "item.completed":
        this.#completedItem(event.item);
        break;
      case "turn.completed":
        this.#completed = true;
        // Codex states the total of the thread.
        if (this.#resumed) this.result.cumulative = true;
        this.result.usage = {
          inputTokens: event.usage.input_tokens,
          outputTokens: event.usage.output_tokens,
          cachedTokens: event.usage.cached_input_tokens,
        };
        break;
      case "turn.failed":
        this.fail(event.error.message);
        break;
      case "error":
        // Codex also reports reconnects this way; only a failed turn is final.
        this.#context.emit({ type: "thought", text: `${event.message}\n` });
        break;
    }
  }

  #tool(item: ThreadItem): void {
    if (item.type === "command_execution") {
      this.#context.emit({ type: "tool", name: "shell", detail: item.command });
    } else if (item.type === "mcp_tool_call") {
      this.#context.emit({ type: "tool", name: `${item.server}.${item.tool}`, detail: "" });
    } else if (item.type === "web_search") {
      this.#context.emit({ type: "tool", name: "web_search", detail: item.query });
    }
  }

  #completedItem(item: ThreadItem): void {
    if (item.type === "agent_message") {
      this.result.text = item.text;
      this.#context.emit({ type: "text", text: `${item.text}\n` });
    } else if (item.type === "reasoning") {
      this.#context.emit({ type: "thought", text: `${item.text}\n` });
    } else if (item.type === "file_change") {
      const files = item.changes.map((change) => `${change.kind} ${change.path}`).join(", ");
      this.#context.emit({ type: "tool", name: "apply_patch", detail: `${item.status}: ${files}` });
    }
  }

  fail(message: string): void {
    const auth = /\b401\b|unauthorized|not logged in|authentication/i.test(message);
    const limited = /\b429\b|usage limit|rate limit|quota/i.test(message);
    this.result.error = { kind: auth ? "auth" : limited ? "rate_limit" : "failed", message };
  }

  finish(): RunResult {
    if (!this.#completed && !this.result.error) this.fail("the turn ended without completing");
    return this.result;
  }
}

export const codex: Agent = {
  async describe(options): Promise<AgentOffer> {
    const offer = { id: "codex", available: false };
    try {
      await import("@openai/codex-sdk");
    } catch {
      return { ...offer, detail: "the Codex SDK is not installed; run `npm ci` in workers/node" };
    }
    const { path, found } = executable(options);
    if (!found) return { ...offer, detail: `no Codex binary was found; ${installHint}` };
    if (!path) {
      return { ...offer, available: true, authenticated: null, detail: "using the version bundled with the SDK" };
    }
    const [version, status] = await Promise.all([
      capture(path, ["--version"]),
      capture(path, ["login", "status"]),
    ]);
    if (version.code !== 0) return { ...offer, detail: `${path} could not be started` };
    // A key in the environment works without a stored sign-in.
    const key = Boolean(process.env["CODEX_API_KEY"]);
    const authenticated = status.code === 0 || key;
    const paysPerUse = key || /api key/i.test(status.stdout + status.stderr);
    return {
      ...offer,
      available: true,
      version: version.stdout.trim().split(" ").at(-1) ?? null,
      authenticated,
      billing: paysPerUse ? "api" : "subscription",
      detail: authenticated ? "Codex is ready" : "not signed in; run `codex login`",
    };
  },

  async quota(options) {
    const { path, found } = executable(options);
    const program = path ?? bundledCodex();
    if (!found || !program) return { windows: [], detail: `no Codex binary was found; ${installHint}` };
    return codexQuota(program);
  },

  async run(params, context): Promise<RunResult> {
    const { Codex } = await import("@openai/codex-sdk");
    const run = new CodexRun(context, Boolean(params.resumeSession));
    const { path, found } = executable(params.options);
    if (!found) {
      run.result.error = { kind: "unavailable", message: `no Codex binary was found; ${installHint}` };
      return run.result;
    }
    try {
      const client = new Codex({ ...(path ? { codexPathOverride: path } : {}) });
      const options = threadOptions(params);
      const thread = params.resumeSession
        ? client.resumeThread(params.resumeSession, options)
        : client.startThread(options);
      const { events } = await thread.runStreamed(params.prompt, { signal: context.signal });
      for await (const event of events) run.handle(event);
    } catch (error) {
      if (!run.result.error) run.fail(errorMessage(error));
    }
    if (context.signal.aborted) run.result.error = { kind: "cancelled", message: "cancelled" };
    return run.finish();
  },
};
