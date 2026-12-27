import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import type { QuotaReport, QuotaWindow } from "./protocol.ts";
import { errorMessage } from "./rpc.ts";

interface CodexWindow {
  usedPercent?: number;
  windowDurationMins?: number | null;
  resetsAt?: number | null;
}

export interface CodexLimits {
  primary?: CodexWindow | null;
  secondary?: CodexWindow | null;
  rateLimitReachedType?: string | null;
}

function windowName(minutes: number | null | undefined, fallback: string): string {
  if (minutes === 300) return "five_hour";
  if (minutes === 10_080) return "seven_day";
  if (!minutes) return fallback;
  return minutes % 1440 === 0 ? `${minutes / 1440}_day` : `${minutes}_minutes`;
}

/** Translates the `rateLimits` object of Codex's app server. */
export function codexWindows(limits: CodexLimits | null | undefined): QuotaWindow[] {
  const windows: QuotaWindow[] = [];
  for (const [fallback, window] of Object.entries({ primary: limits?.primary, secondary: limits?.secondary })) {
    if (!window || typeof window.usedPercent !== "number") continue;
    windows.push({
      window: windowName(window.windowDurationMins, fallback),
      usedPercent: window.usedPercent,
      limited: window.usedPercent >= 100,
      ...(window.resetsAt ? { resetsAt: window.resetsAt } : {}),
    });
  }
  return windows;
}

/** Asks Codex's documented app server. It starts no session and costs nothing. */
export async function codexQuota(program: string, timeout = 15_000): Promise<QuotaReport> {
  const child = spawn(program, ["app-server"], { stdio: ["pipe", "pipe", "ignore"], windowsHide: true });
  const waiting = new Map<number, (message: any) => void>();
  const ended = new Promise<never>((_, reject) => {
    child.on("error", reject);
    child.on("exit", () => reject(new Error("the app server ended")));
    setTimeout(() => reject(new Error("the app server did not answer in time")), timeout).unref();
  });
  ended.catch(() => {});
  child.stdin.on("error", () => {});
  createInterface({ input: child.stdout }).on("line", (line) => {
    try {
      const message = JSON.parse(line);
      waiting.get(message.id)?.(message);
    } catch {
      // Not a message.
    }
  });
  let id = 0;
  const send = (message: object) => child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
  const call = (method: string, params?: object): Promise<any> => {
    const own = ++id;
    const answer = new Promise((resolve, reject) => {
      waiting.set(own, (message) =>
        message.error ? reject(new Error(message.error.message)) : resolve(message.result),
      );
    });
    send({ id: own, method, ...(params ? { params } : {}) });
    return Promise.race([answer, ended]);
  };
  try {
    await call("initialize", { clientInfo: { name: "agent_router", title: "Agent Router", version: "0.1.0" } });
    send({ method: "initialized" });
    const windows = codexWindows((await call("account/rateLimits/read"))?.rateLimits);
    return { windows, detail: windows.length ? "reported by Codex" : "Codex reports no limits for this account" };
  } catch (error) {
    return { windows: [], detail: `Codex did not report its limits: ${errorMessage(error)}` };
  } finally {
    child.stdin.end();
    child.kill();
  }
}

/** The part of Claude's `rate_limit_event` that is used here. */
export interface ClaudeLimit {
  status?: string;
  resetsAt?: number;
  rateLimitType?: string;
  utilization?: number;
}

export function claudeWindow(info: ClaudeLimit | undefined): QuotaWindow | undefined {
  if (!info?.rateLimitType) return undefined;
  // A share between 0 and 1, which can go slightly beyond.
  const used = typeof info.utilization === "number" ? info.utilization * 100 : undefined;
  return {
    window: info.rateLimitType,
    limited: info.status === "rejected",
    ...(used === undefined ? {} : { usedPercent: Math.min(100, used) }),
    ...(info.resetsAt ? { resetsAt: info.resetsAt } : {}),
  };
}
