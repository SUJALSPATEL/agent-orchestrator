import assert from "node:assert/strict";
import { createServer, connect, type AddressInfo, type Server } from "node:net";
import { test } from "node:test";
import { threadOptions } from "../src/codex.ts";
import { gateway } from "../src/gateway.ts";
import type { RunParams } from "../src/protocol.ts";
import { outputOf, shellCall, toolNames } from "../src/rehearsal.ts";

async function listen(server: Server): Promise<number> {
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  return (server.address() as AddressInfo).port;
}

function ask(port: number, request: string): Promise<string> {
  return new Promise((resolve, reject) => {
    let answer = "";
    const socket = connect(port, "127.0.0.1", () => socket.write(request));
    socket.on("data", (data) => (answer += data)).on("close", () => resolve(answer)).on("error", reject);
  });
}

test("the gateway only leads to the hosts it was given", async () => {
  const service = createServer((socket) => socket.end("hello from the service"));
  const port = await listen(service);
  const server = gateway(["localhost"], port);
  const door = await listen(server);
  const tunnel = (target: string) => ask(door, `CONNECT ${target} HTTP/1.1\r\nHost: ${target}\r\n\r\n`);
  try {
    assert.match(await tunnel(`localhost:${port}`), /^HTTP\/1.1 200[^]*hello from the service$/);
    for (const target of [
      `127.0.0.1:${port}`, `localhost:${port + 1}`, "github.com:443", `localhost.evil.example:${port}`,
      `evil.example/localhost:${port}`, `x@localhost:${port}`,
    ]) {
      assert.match(await tunnel(target), /^HTTP\/1.1 (403|400)/, target);
    }
    const plain = await ask(door, `GET http://localhost:${port}/ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`);
    assert.match(plain, /^HTTP\/1.1 403/);
  } finally {
    server.close();
    service.close();
  }
});

test("only in a container does Codex go without its own sandbox", () => {
  const params: RunParams = { agent: "codex", prompt: "p", cwd: "/work", access: "write" };
  assert.equal(threadOptions(params).sandboxMode, "workspace-write");
  const inside = threadOptions(params, true);
  assert.deepEqual([inside.sandboxMode, inside.approvalPolicy], ["danger-full-access", "never"]);
  assert.deepEqual([inside.networkAccessEnabled, inside.webSearchMode], [false, "disabled"]);
  process.env["ROUTER_CONTAINER"] = "1";
  assert.equal(threadOptions(params).sandboxMode, "workspace-write", "saying so is not enough");
  delete process.env["ROUTER_CONTAINER"];
});

test("a rehearsal finds the shell of different versions of Codex and its output", () => {
  const nested = { input: [{ type: "additional_tools", tools: [{ type: "namespace", name: "functions", tools: [{ type: "custom", name: "exec" }] }] }] };
  assert.deepEqual(toolNames(nested), ["exec"]);
  assert.equal(shellCall(["exec"], "ls")?.["type"], "custom_tool_call");
  assert.equal(shellCall(["wait", "shell_command"], "ls")?.["name"], "shell_command");
  assert.equal(shellCall(["wait"], "ls"), undefined);
  const parts = [{ type: "input_text", text: "Script completed\nOutput:\n" }, { type: "input_text", text: '{"exit_code":0,"output":"a\\nb"}' }];
  assert.equal(outputOf({ type: "custom_tool_call_output", output: parts }), "a\nb");
  assert.equal(outputOf({ type: "function_call_output", output: "plain" }), "plain");
});
