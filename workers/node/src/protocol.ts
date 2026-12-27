/** Worker protocol, version 1. The specification is `protocol/worker-v1.md`. */

export const PROTOCOL_VERSION = 1;

export interface AgentOffer {
  id: string;
  available: boolean;
  version?: string | null;
  /** `null` when it cannot be determined cheaply. */
  authenticated?: boolean | null;
  detail: string;
  /** `api` if use is charged per token and not covered by a subscription. */
  billing?: "api" | "subscription";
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

export type ErrorKind = "auth" | "budget" | "cancelled" | "unavailable" | "rate_limit" | "failed";

export interface RunResult {
  text: string;
  error?: { kind: ErrorKind; message: string };
  sessionId?: string;
  model?: string;
  /** Who answered, if the agent says so. */
  provider?: string;
  usage: { inputTokens?: number; outputTokens?: number; cachedTokens?: number };
  estimatedCostUsd?: number;
  /** Usage and cost include earlier runs of the resumed session. */
  cumulative?: boolean;
  /** Requests that had to be repeated. */
  retries?: number;
}

/** One limit of the whole account, in percent of the provider's own unit. */
export interface QuotaWindow {
  window: string;
  usedPercent?: number;
  limited: boolean;
  /** Seconds since 1970. */
  resetsAt?: number;
}

export interface QuotaReport {
  windows: QuotaWindow[];
  detail: string;
}

export type AgentEvent =
  | { type: "session"; id: string }
  | { type: "text"; text: string }
  | { type: "thought"; text: string }
  | { type: "tool"; name: string; detail: string }
  | { type: "quota"; windows: QuotaWindow[] };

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
  /** Limits of the account, if they can be asked for without a session. */
  quota(options: Record<string, unknown>): Promise<QuotaReport>;
}
