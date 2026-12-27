import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { buildOptions, ClaudeRun, claudeProvider, toAction } from "../src/claude.ts";
import { codexModel, CodexRun, threadOptions } from "../src/codex.ts";
import { claudeWindow, codexWindows } from "../src/quota.ts";
import { condense } from "../src/skimroom.ts";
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

test("resumed, limited and interrupted sessions are accounted for", () => {
  const { context, events } = recorder();
  const run = new ClaudeRun(context, true);
  const usage = (output_tokens: number) => ({ input_tokens: 1, cache_read_input_tokens: 2, output_tokens });
  // The same message arrives once per block of content.
  for (const [id, output] of [["a", 1], ["a", 5], ["b", 7]] as const) {
    run.handle({ type: "assistant", error: "rate_limit", message: { id, content: [], usage: usage(output) } } as any);
  }
  run.handle({ type: "system", subtype: "api_retry" } as any);
  const info = { status: "rejected", rateLimitType: "five_hour", utilization: 1.02, resetsAt: 9 };
  run.handle({ type: "rate_limit_event", rate_limit_info: info } as any);
  const partial = run.finish();
  assert.deepEqual(partial.usage, { inputTokens: 6, outputTokens: 12, cachedTokens: 4 });
  assert.deepEqual([partial.error?.kind, partial.retries, partial.cumulative], ["rate_limit", 1, undefined]);
  assert.deepEqual(events, [
    { type: "quota", windows: [{ window: "five_hour", usedPercent: 100, limited: true, resetsAt: 9 }] },
  ]);

  const whole = { type: "result", subtype: "success", result: "", session_id: "s", modelUsage: {}, total_cost_usd: 1 };
  run.handle(whole as any);
  assert.equal(run.finish().cumulative, true, "the total of a resumed session includes what came before");

  const codex = new CodexRun(context);
  codex.handle({ type: "turn.failed", error: { message: "You've hit your usage limit." } });
  assert.equal(codex.finish().error?.kind, "rate_limit");
});

test("the model and provider are those that were used, or unknown", async (t) => {
  assert.equal(claudeProvider({}), "anthropic");
  assert.equal(claudeProvider({ CLAUDE_CODE_USE_BEDROCK: "1" }), "bedrock");
  assert.equal(claudeProvider({ ANTHROPIC_BASE_URL: "http://localhost:1" }), undefined);

  const home = await mkdtemp(join(tmpdir(), "codex-home-"));
  t.after(() => rm(home, { recursive: true }));
  const now = new Date(2026, 11, 27, 18, 40);
  const id = now.getTime().toString(16).padStart(12, "0");
  const thread = `${id.slice(0, 8)}-${id.slice(8)}-7000-8000-000000000001`;
  assert.deepEqual(await codexModel(home, thread), {});
  const folder = join(home, "sessions", "2026", "12", "27");
  await mkdir(folder, { recursive: true });
  const line = (type: string, payload: object) => JSON.stringify({ type, payload });
  const log = [
    line("session_meta", { model_provider: "openai", instructions: "turn_context" }),
    line("turn_context", { model: "first" }), line("response_item", { text: "\"turn_context\" model" }),
    line("turn_context", { model: "second" }), '{"type":"turn_context","payl',
  ];
  await writeFile(join(folder, `rollout-2026-12-27T18-40-51-${thread}.jsonl`), log.join("\n"));
  assert.deepEqual(await codexModel(home, thread), { model: "second", provider: "openai" });
  assert.deepEqual(await codexModel(home, "not-an-id"), {});
});

test("Skimroom condenses a log without leaving references to its own memory", async () => {
  class InMemoryContentStore {}
  const optimize = async ({ content }: { content?: string }) => ({
    changed: content !== "short",
    optimizedContent: "a\n[skimroom: 8 of 10 identical lines omitted]\na\n[skimroom: full original retained at skimroom://v1/0]",
  });
  const library = { InMemoryContentStore, createSkimroom: () => ({ optimize }) };
  assert.equal(await condense(library, "long"), "a\n[skimroom: 8 of 10 identical lines omitted]\na");
  assert.equal(await condense(library, "short"), "short");
});

test("limits are reported in the providers' own windows", () => {
  const primary = { usedPercent: 40, windowDurationMins: 300, resetsAt: 7 };
  assert.deepEqual(codexWindows({ primary, secondary: { usedPercent: 100, windowDurationMins: 10_080 } }), [
    { window: "five_hour", usedPercent: 40, limited: false, resetsAt: 7 },
    { window: "seven_day", usedPercent: 100, limited: true },
  ]);
  assert.deepEqual(codexWindows(undefined), []);
  assert.deepEqual(claudeWindow({ status: "allowed", rateLimitType: "seven_day", utilization: 0.25 }), {
    window: "seven_day", usedPercent: 25, limited: false,
  });
  assert.equal(claudeWindow({ status: "allowed" }), undefined);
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
