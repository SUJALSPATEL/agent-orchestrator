import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { buildOptions, ClaudeRun, toAction } from "../src/claude.ts";
import { CodexRun, threadOptions } from "../src/codex.ts";
import type { Action, AgentEvent, RunContext, RunParams } from "../src/protocol.ts";

const params: RunParams = { agent: "claude", prompt: "p", cwd: "/w", access: "read_only" };

function recorder(allowed = true) {
  const events: AgentEvent[] = [];
  const asked: Action[] = [];
  const context: RunContext = {
    signal: new AbortController().signal,
    emit: (event) => events.push(event),
    authorize: async (action) => (asked.push(action), { allowed, reason: "policy" }),
  };
  return { events, asked, context };
}

test("Claude never loads repository settings and only gets the tools it needs", () => {
  const { context } = recorder();
  const readOnly = buildOptions(params, context, new AbortController());
  assert.deepEqual(readOnly.settingSources, []);
  assert.deepEqual(readOnly.tools, ["Read", "Glob", "Grep", "Bash"]);
  const write = buildOptions({ ...params, access: "write", maxCostUsd: 2 }, context, new AbortController());
  assert.ok(Array.isArray(write.tools) && write.tools.includes("Edit") && !write.tools.includes("WebFetch"));
  assert.equal(write.maxBudgetUsd, 2);
  assert.notEqual(write.permissionMode, "bypassPermissions");
});

test("every Claude tool call is decided by the host", async () => {
  const { context, asked } = recorder(false);
  const hook = buildOptions(params, context, new AbortController()).hooks?.PreToolUse?.[0]?.hooks[0];
  assert.ok(hook);
  const input = { hook_event_name: "PreToolUse", tool_name: "Bash", tool_input: { command: "ls" } } as any;
  const output = (await hook(input, "id", { signal: context.signal })) as any;
  assert.equal(output.hookSpecificOutput.permissionDecision, "deny");
  assert.deepEqual(asked, [{ action: "shell", command: "ls" }]);
  assert.deepEqual(toAction("mcp__x__y", {}), { action: "other", name: "mcp__x__y" });
  assert.deepEqual(toAction("Write", { file_path: "a" }), { action: "write", path: "a" });
});

test("Claude results carry usage, cost and failures", () => {
  const { context, events } = recorder();
  const run = new ClaudeRun(context);
  run.handle({ type: "system", subtype: "init", session_id: "s", model: "m" } as any);
  run.handle({
    type: "assistant", parent_tool_use_id: null,
    message: { content: [{ type: "text", text: "hi" }, { type: "tool_use", name: "Read", input: { file_path: "a" } }] },
  } as any);
  const usage = { inputTokens: 1, outputTokens: 2, cacheReadInputTokens: 3, cacheCreationInputTokens: 4 };
  const result = { type: "result", session_id: "s", total_cost_usd: 0.5, modelUsage: { m: usage } };
  run.handle({ ...result, subtype: "success", is_error: false, result: "done" } as any);
  assert.deepEqual(run.finish(), {
    text: "done", sessionId: "s", model: "m", estimatedCostUsd: 0.5,
    usage: { inputTokens: 8, outputTokens: 2, cachedTokens: 3 },
  });
  assert.deepEqual(events.map((e) => e.type), ["session", "text", "tool"]);

  const limited = new ClaudeRun(context);
  limited.handle({ ...result, subtype: "error_max_budget_usd", errors: [] } as any);
  assert.equal(limited.finish().error?.kind, "budget");
  assert.equal(new ClaudeRun(context).finish().error?.kind, "failed", "silence is not success");
});

test("Codex is sandboxed according to the role and reports its turn", () => {
  assert.equal(threadOptions(params).sandboxMode, "read-only");
  const write = threadOptions({ ...params, access: "write" });
  assert.deepEqual([write.sandboxMode, write.networkAccessEnabled], ["workspace-write", false]);

  const { context, events } = recorder();
  const run = new CodexRun(context);
  run.handle({ type: "thread.started", thread_id: "t" });
  run.handle({ type: "item.started", item: { id: "1", type: "command_execution", command: "ls", aggregated_output: "", status: "in_progress" } });
  run.handle({ type: "item.completed", item: { id: "2", type: "agent_message", text: "done" } });
  assert.equal(new CodexRun(context).finish().error?.kind, "failed", "an incomplete turn is a failure");
  const usage = { input_tokens: 5, cached_input_tokens: 1, cache_write_input_tokens: 0, output_tokens: 2, reasoning_output_tokens: 0 };
  run.handle({ type: "turn.completed", usage });
  const result = run.finish();
  assert.deepEqual([result.text, result.sessionId, result.usage.inputTokens, result.error], ["done", "t", 5, undefined]);
  assert.deepEqual(events.map((e) => e.type), ["session", "tool", "text"]);
});

test("the worker process answers over stdio and exits with its host", async () => {
  const child = spawn(process.execPath, [fileURLToPath(new URL("../src/main.ts", import.meta.url))], {
    stdio: ["pipe", "pipe", "inherit"],
  });
  const replies = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const ask = async (message: object) => {
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id: 1, ...message })}\n`);
    return JSON.parse((await replies.next()).value!);
  };
  assert.match((await ask({ method: "initialize", params: { agent: "nobody" } })).error.message, /nobody/);
  assert.equal((await ask({ method: "nonsense" })).error.code, -32601);
  child.stdin.end();
  assert.equal(await new Promise((resolve) => child.on("exit", resolve)), 0);
});
