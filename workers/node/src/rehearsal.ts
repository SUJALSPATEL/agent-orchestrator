/**
 * Lets the real Codex run given commands, without a model and without an account:
 * a server on this machine takes the place of the service and asks for them. This
 * shows what Codex' own process can reach, with the options of a real session.
 *
 * Reads {command, cwd, access} from standard input and prints the output.
 */
import { createServer, type IncomingMessage } from "node:http";
import type { AddressInfo } from "node:net";
import { json } from "node:stream/consumers";
import { threadOptions } from "./codex.ts";
import { bundledCodex, findNpmCodex, findProgram } from "./programs.ts";

interface Offered { type: string; name?: string; tools?: Offered[] }
interface Item { type: string; tools?: Offered[]; output?: unknown }
interface Request { tools?: Offered[]; input?: Item[] }

/** Tools are listed in the request or in its input, and may be grouped. */
export function toolNames(request: Request): string[] {
  const flat = (tools: Offered[] = []): string[] => tools.flatMap((t) => (t.tools ? flat(t.tools) : [t.name ?? t.type]));
  return [...flat(request.tools), ...(request.input ?? []).flatMap((item) => flat(item.tools))];
}

/** What Codex calls its shell depends on its version and the model. */
export function shellCall(names: string[], command: string): Record<string, unknown> | undefined {
  const own = { id: "c_1", call_id: "call_1" };
  if (names.includes("exec")) {
    const input = `text(await tools.exec_command(${JSON.stringify({ cmd: command, yield_time_ms: 30_000 })}));`;
    return { ...own, type: "custom_tool_call", name: "exec", input };
  }
  const forms: Record<string, unknown> = {
    exec_command: { cmd: command, yield_time_ms: 30_000 },
    shell_command: { command, timeout_ms: 30_000 },
  };
  const name = Object.keys(forms).find((form) => names.includes(form));
  return name ? { ...own, type: "function_call", name, arguments: JSON.stringify(forms[name]) } : undefined;
}

/** The output of the command, whatever it is wrapped in. */
export function outputOf(item: Item): string {
  const texts = (value: unknown): string =>
    Array.isArray(value) ? value.map((part) => texts(part?.text)).join("\n") : typeof value === "string" ? value : "";
  const all = texts(item.output);
  // `exec` answers with a line about itself and the result of the tool as JSON.
  for (const line of all.split("\n")) {
    if (!line.startsWith("{")) continue;
    try {
      const { output } = JSON.parse(line);
      if (typeof output === "string") return output;
    } catch {
      // Then it is output as it is.
    }
  }
  return all;
}

export async function rehearse(command: string, cwd: string, access: "read_only" | "write"): Promise<string> {
  let output: string | undefined;
  let problem = "Codex did not run the command";
  const server = createServer(async (request: IncomingMessage, response) => {
    if (request.method !== "POST" || !request.url?.endsWith("/responses")) return void response.writeHead(404).end();
    const body = (await json(request)) as Request;
    const done = body.input?.find((item) => item.type.endsWith("tool_call_output") || item.type === "function_call_output");
    if (done) output = outputOf(done);
    const names = toolNames(body);
    const call = done ? undefined : shellCall(names, command);
    if (!done && !call) problem = `Codex offers no known shell, but ${names.join(", ")}`;
    const item = call ?? { type: "message", id: "m", role: "assistant", content: [{ type: "output_text", text: "done" }] };
    const usage = { input_tokens: 0, input_tokens_details: null, output_tokens: 0, output_tokens_details: null, total_tokens: 0 };
    response.writeHead(200, { "content-type": "text/event-stream" });
    for (const event of [
      { type: "response.created", response: { id: "r" } },
      { type: "response.output_item.done", output_index: 0, item },
      { type: "response.completed", response: { id: "r", usage } },
    ]) response.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`);
    response.end();
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const { Codex } = await import("@openai/codex-sdk");
    const path = bundledCodex() ?? findProgram("codex") ?? findNpmCodex();
    const client = new Codex({
      ...(path ? { codexPathOverride: path } : {}),
      config: {
        model_provider: "rehearsal",
        model_providers: {
          rehearsal: {
            name: "rehearsal",
            base_url: `http://127.0.0.1:${(server.address() as AddressInfo).port}/v1`,
            wire_api: "responses",
          },
        },
      },
    });
    const options = threadOptions({ agent: "codex", prompt: "", cwd, access });
    const signal = AbortSignal.timeout(90_000);
    const turn = await client.startThread(options).run("Rehearsal.", { signal });
    if (output === undefined) throw new Error(`${problem} ${turn.finalResponse}`);
    return output;
  } finally {
    server.closeAllConnections();
    server.close();
  }
}

if (import.meta.main) {
  const asked = (await json(process.stdin)) as { command: string; cwd: string; access: "read_only" | "write" };
  process.stdout.write(`${await rehearse(asked.command, asked.cwd, asked.access)}\n`);
  process.exit(0);
}
