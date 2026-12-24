import { createInterface } from "node:readline";
import type { Readable, Writable } from "node:stream";

type Handler = (params: any) => unknown;

/** JSON-RPC 2.0 peer exchanging one message per line. */
export class Peer {
  #output: Writable;
  #handlers: Record<string, Handler>;
  #pending = new Map<number, { resolve(value: any): void; reject(error: Error): void }>();
  #nextId = 1;
  /** Settles once the host has closed the connection. */
  readonly closed: Promise<void>;

  constructor(input: Readable, output: Writable, handlers: Record<string, Handler>) {
    this.#output = output;
    this.#handlers = handlers;
    const lines = createInterface({ input, crlfDelay: Infinity });
    lines.on("line", (line) => void this.#receive(line));
    this.closed = new Promise((resolve) => lines.on("close", resolve));
    void this.closed.then(() => {
      for (const { reject } of this.#pending.values()) reject(new Error("the host disconnected"));
    });
  }

  notify(method: string, params: unknown): void {
    this.#send({ method, params });
  }

  request<T>(method: string, params: unknown): Promise<T> {
    const id = this.#nextId++;
    return new Promise((resolve, reject) => {
      this.#pending.set(id, { resolve, reject });
      this.#send({ id, method, params });
    });
  }

  #send(message: object): void {
    this.#output.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
  }

  async #receive(line: string): Promise<void> {
    if (!line.trim()) return;
    let message: any;
    try {
      message = JSON.parse(line);
    } catch {
      this.#send({ id: null, error: { code: -32700, message: "invalid JSON" } });
      return;
    }
    if (typeof message.method !== "string") {
      const waiting = this.#pending.get(message.id);
      this.#pending.delete(message.id);
      if (message.error) waiting?.reject(new Error(message.error.message));
      else waiting?.resolve(message.result);
      return;
    }
    const answered = message.id !== undefined;
    const handler = this.#handlers[message.method];
    if (!handler) {
      if (answered) this.#fail(message.id, -32601, `unknown method '${message.method}'`);
      return;
    }
    try {
      const result = await handler(message.params ?? {});
      if (answered) this.#send({ id: message.id, result: result ?? {} });
    } catch (error) {
      if (answered) this.#fail(message.id, -32603, errorMessage(error));
    }
  }

  #fail(id: unknown, code: number, message: string): void {
    this.#send({ id, error: { code, message } });
  }
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
