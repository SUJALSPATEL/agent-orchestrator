/** Worker protocol, version 1. The specification is `protocol/worker-v1.md`. */

export const PROTOCOL_VERSION = 1;

export interface AgentOffer {
  id: string;
  available: boolean;
  version?: string | null;
  /** `null` when it cannot be determined cheaply. */
  authenticated?: boolean | null;
  detail: string;
}

export interface RunParams {
  agent: string;
  prompt: string;
  cwd: string;
  access: "read_only" | "write";
  model?: string | null;
  resumeSession?: string | null;
  maxCostUsd?: number | null;
  network?: boolean;
  options?: Record<string, unknown>;
}

export type ErrorKind = "auth" | "budget" | "cancelled" | "unavailable" | "failed";

export interface RunResult {
  text: string;
  error?: { kind: ErrorKind; message: string };
  sessionId?: string;
  model?: string;
  usage: { inputTokens?: number; outputTokens?: number; cachedTokens?: number };
  estimatedCostUsd?: number;
}

export type AgentEvent =
  | { type: "session"; id: string }
  | { type: "text"; text: string }
  | { type: "thought"; text: string }
  | { type: "tool"; name: string; detail: string };

/** Something the agent wants to do. The host decides whether it may. */
export type Action =
  | { action: "read"; path: string }
  | { action: "write"; path: string }
  | { action: "shell"; command: string }
  | { action: "network"; target: string }
  | { action: "other"; name: string };

export interface Permission {
  allowed: boolean;
  reason: string;
}

export interface RunContext {
  signal: AbortSignal;
  emit(event: AgentEvent): void;
  authorize(action: Action): Promise<Permission>;
}

export interface Agent {
  describe(options: Record<string, unknown>): Promise<AgentOffer>;
  run(params: RunParams, context: RunContext): Promise<RunResult>;
}
