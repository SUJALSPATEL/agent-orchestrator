import type { HookCallback, Options, PermissionResult, SDKMessage } from "@anthropic-ai/claude-agent-sdk";
import { capture, findProgram, stringOption } from "./programs.ts";
import type { Action, Agent, AgentOffer, ErrorKind, RunContext, RunParams, RunResult } from "./protocol.ts";
import { errorMessage } from "./rpc.ts";

const READ_TOOLS = ["Read", "Glob", "Grep", "Bash"];
const WRITE_TOOLS = ["Edit", "Write", "NotebookEdit"];
const NETWORK_TOOLS = ["WebFetch", "WebSearch"];

const INSTRUCTIONS =
  "You are one step of an automated workflow; nobody can answer questions. If CLAUDE.md, AGENTS.md or " +
  "CONTRIBUTING.md exist, read them for conventions. A denied tool call is final: work within it.";

/** Translates a Claude tool call into terms the host's policy understands. */
export function toAction(tool: string, input: Record<string, unknown>): Action {
  const field = (name: string) => (typeof input[name] === "string" ? (input[name] as string) : undefined);
  switch (tool) {
    case "Read":
      return { action: "read", path: field("file_path") ?? "" };
    case "Glob":
    case "Grep":
      return { action: "read", path: field("path") ?? "." };
    case "Edit":
    case "Write":
      return { action: "write", path: field("file_path") ?? "" };
    case "NotebookEdit":
      return { action: "write", path: field("notebook_path") ?? "" };
    case "Bash":
      return { action: "shell", command: field("command") ?? "" };
    case "WebFetch":
    case "WebSearch":
      return { action: "network", target: field("url") ?? field("query") ?? "" };
    default:
      return { action: "other", name: tool };
  }
}

function describeTool(tool: string, input: Record<string, unknown>): string {
  const action = toAction(tool, input);
  if (action.action === "shell") return action.command;
  if (action.action === "network") return action.target;
  if (typeof input["pattern"] === "string") return input["pattern"];
  return "path" in action ? action.path : "";
}

/** The environment without traces of a surrounding Claude Code session. */
function cleanEnvironment(): Record<string, string | undefined> {
  const keep = /^CLAUDE_CODE_(OAUTH_TOKEN|USE_[A-Z]+|GIT_BASH_PATH)$/;
  return Object.fromEntries(
    Object.entries(process.env).filter(
      ([name]) => name !== "CLAUDECODE" && (!name.startsWith("CLAUDE_CODE_") || keep.test(name)),
    ),
  );
}

function executable(options: Record<string, unknown> | undefined): string | undefined {
  // An installed Claude Code carries the user's own version and sign-in;
  // without one, the SDK falls back to its bundled binary.
  return stringOption(options, "executable") ?? findProgram("claude");
}

export function buildOptions(params: RunParams, context: RunContext, abort: AbortController): Options {
  const decide = async (tool: string, input: Record<string, unknown>) => context.authorize(toAction(tool, input));
  // A hook sees every call, including those the SDK would approve by itself.
  const gate: HookCallback = async (input) => {
    if (input.hook_event_name !== "PreToolUse") return {};
    const answer = await decide(input.tool_name, (input.tool_input ?? {}) as Record<string, unknown>);
    return {
      hookSpecificOutput: {
        hookEventName: "PreToolUse",
        permissionDecision: answer.allowed ? "allow" : "deny",
        permissionDecisionReason: answer.reason,
      },
    };
  };
  const program = executable(params.options);
  const effort = stringOption(params.options, "effort");
  return {
    cwd: params.cwd,
    abortController: abort,
    env: cleanEnvironment(),
    // Settings in the repository could define hooks or permissions, and the
    // repository is not trusted.
    settingSources: [],
    strictMcpConfig: true,
    systemPrompt: { type: "preset", preset: "claude_code", append: INSTRUCTIONS },
    tools: [
      ...READ_TOOLS,
      ...(params.access === "write" ? WRITE_TOOLS : []),
      ...(params.network ? NETWORK_TOOLS : []),
    ],
    permissionMode: "default",
    hooks: { PreToolUse: [{ hooks: [gate] }] },
    canUseTool: async (tool, input): Promise<PermissionResult> => {
      const answer = await decide(tool, input);
      return answer.allowed
        ? { behavior: "allow", updatedInput: input }
        : { behavior: "deny", message: answer.reason };
    },
    ...(program ? { pathToClaudeCodeExecutable: program } : {}),
    ...(params.model ? { model: params.model } : {}),
    ...(params.resumeSession ? { resume: params.resumeSession } : {}),
    ...(params.maxCostUsd ? { maxBudgetUsd: params.maxCostUsd } : {}),
    ...(effort ? { effort: effort as NonNullable<Options["effort"]> } : {}),
  };
}

/** Accumulates SDK messages into a result. */
export class ClaudeRun {
  result: RunResult = { text: "", usage: {} };
  #context: RunContext;
  #authFailed = false;
  #finished = false;

  constructor(context: RunContext) {
    this.#context = context;
  }

  handle(message: SDKMessage): void {
    switch (message.type) {
      case "system":
        if (message.subtype === "init") {
          this.result.sessionId = message.session_id;
          this.result.model = message.model;
          this.#context.emit({ type: "session", id: message.session_id });
        }
        break;
      case "assistant":
        if (message.error === "authentication_failed") this.#authFailed = true;
        // Subagents report to the main agent, not to the user.
        if (message.parent_tool_use_id) break;
        for (const block of message.message.content) {
          if (block.type === "text") this.#context.emit({ type: "text", text: `${block.text}\n` });
          if (block.type === "thinking" && block.thinking) {
            this.#context.emit({ type: "thought", text: `${block.thinking}\n` });
          }
          if (block.type === "tool_use") {
            const input = (block.input ?? {}) as Record<string, unknown>;
            this.#context.emit({ type: "tool", name: block.name, detail: describeTool(block.name, input) });
          }
        }
        break;
      case "result": {
        this.#finished = true;
        this.result.sessionId = message.session_id;
        this.result.estimatedCostUsd = message.total_cost_usd;
        let [input, output, cached] = [0, 0, 0];
        for (const usage of Object.values(message.modelUsage)) {
          input += usage.inputTokens + usage.cacheReadInputTokens + usage.cacheCreationInputTokens;
          output += usage.outputTokens;
          cached += usage.cacheReadInputTokens;
        }
        this.result.usage = { inputTokens: input, outputTokens: output, cachedTokens: cached };
        if (message.subtype === "success") {
          this.result.text = message.result;
          if (message.is_error) this.fail(this.#authFailed ? "auth" : "failed", message.result);
        } else {
          const kind = message.subtype === "error_max_budget_usd" ? "budget" : "failed";
          this.fail(kind, message.errors.join("; ") || message.subtype);
        }
        break;
      }
    }
  }

  fail(kind: ErrorKind, message: string): void {
    this.result.error = { kind, message };
  }

  finish(): RunResult {
    if (!this.#finished && !this.result.error) this.fail("failed", "the session ended without a result");
    return this.result;
  }
}

export const claude: Agent = {
  async describe(options): Promise<AgentOffer> {
    const offer = { id: "claude", available: false };
    try {
      await import("@anthropic-ai/claude-agent-sdk");
    } catch {
      return { ...offer, detail: "the Claude Agent SDK is not installed; run `npm ci` in workers/node" };
    }
    const program = executable(options);
    if (!program) {
      return { ...offer, available: true, authenticated: null, detail: "using the version bundled with the SDK" };
    }
    const [version, status] = await Promise.all([
      capture(program, ["--version"]),
      capture(program, ["auth", "status", "--json"]),
    ]);
    if (version.code !== 0) return { ...offer, detail: `${program} could not be started` };
    let authenticated: boolean | null = null;
    let method = "";
    try {
      const parsed = JSON.parse(status.stdout) as { loggedIn?: boolean; authMethod?: string };
      authenticated = parsed.loggedIn ?? null;
      method = parsed.authMethod ? ` (${parsed.authMethod})` : "";
    } catch {
      // Older versions cannot report their status.
    }
    return {
      ...offer,
      available: true,
      version: version.stdout.trim().split(" ")[0] ?? null,
      authenticated,
      detail: authenticated === false ? "not signed in; run `claude auth login`" : `Claude Code is ready${method}`,
    };
  },

  async run(params, context): Promise<RunResult> {
    const { query } = await import("@anthropic-ai/claude-agent-sdk");
    const abort = new AbortController();
    context.signal.addEventListener("abort", () => abort.abort(), { once: true });
    const run = new ClaudeRun(context);
    try {
      for await (const message of query({ prompt: params.prompt, options: buildOptions(params, context, abort) })) {
        run.handle(message);
      }
    } catch (error) {
      // The SDK may throw after it has already delivered an error result.
      if (!run.result.error) run.fail("failed", errorMessage(error));
    }
    if (context.signal.aborted) run.fail("cancelled", "cancelled");
    return run.finish();
  },
};
