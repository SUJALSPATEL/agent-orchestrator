/** Shapes of the local API, as serialised by the Rust crates. */

export type RunState =
  | "created" | "discovering" | "exploring" | "planning" | "awaiting_plan_approval" | "implementing"
  | "awaiting_handoff" | "testing" | "repairing" | "reviewing" | "answering" | "awaiting_final_approval"
  | "integrating" | "completed" | "needs_attention" | "rejected" | "failed" | "cancelled";

export type Role = "explorer" | "planner" | "implementer" | "debugger" | "reviewer" | "summariser" | "general";

export interface Plan { summary: string; steps: string[]; acceptance_criteria: string[]; risks: string[] }
export interface Finding { severity: "blocking" | "major" | "minor"; file: string | null; line: number | null; message: string }
export interface Review {
  verdict: "approve" | "request_changes" | "inconclusive";
  summary: string;
  findings: Finding[];
  criteria: { criterion: string; met: boolean; evidence: string }[];
  reviewer: string;
  independent: boolean;
}

export type VerificationStatus =
  | "passed" | "fixed" | "pre_existing_failures" | "failed" | "regression" | "flaky" | "inconclusive"
  | "compromised" | "unverified";
export interface Concern { kind: string; path: string | null; message: string; blocking: boolean }
export interface Verification {
  status: VerificationStatus; summary: string; concerns: Concern[];
  new_failures: string[]; remaining_failures: string[]; fixed: string[]; flaky: string[];
  original_tests_pass?: boolean | null; regressed?: boolean | null; integrity?: "intact" | "altered" | "unknown" | null;
}
export type Stage = "baseline" | "change" | "rerun" | "original" | "combined" | "target";

export interface Assessment {
  kind: string; complexity: string; risk: string; reasons: string[];
  confidence?: string;
  estimate?: { runs: number; sessions: number; agent_minutes: number; usd: number | null } | null;
}

export interface Run {
  id: string;
  request: { task: string; repo: string; profile: string; role: Role | null };
  state: RunState;
  created_at: string;
  updated_at: string;
  assessment: Assessment | null;
  workspace: { worktree: string; branch: string; target_branch: string | null } | null;
  plan: Plan | null;
  /** Stages that should have taken place but could not, by role. */
  skipped?: Partial<Record<Role, string>>;
  verified: boolean | null;
  verification: Verification | null;
  /** The change merged with newer commits of the target branch. */
  combined: { target_commit: string; commit: string; verification: Verification } | null;
  review: Review | null;
  /** What the change itself says about its risk. */
  change_risk?: { level: string; signals: string[]; needs_review: boolean } | null;
  handoff_file: string | null;
  answer: string | null;
  integrated_commit: string | null; pull_request?: string | null;
  error: string | null;
  interrupted: boolean;
}

export type Cost =
  | { kind: "reported"; usd: number }
  | { kind: "estimated"; usd: number }
  | { kind: "subscription" }
  | { kind: "unknown" };
export interface Usage { input_tokens: number | null; output_tokens: number | null; cached_tokens: number | null }

export interface Step {
  id: string; role: Role; agent: string; model: string | null;
  status: "running" | "succeeded" | "failed" | "cancelled" | "handed_off";
  duration_ms: number | null; usage: Usage; cost: Cost; tool_calls: number; error: string | null;
  /** Whether the work held up when checked, reviewed or decided on. */
  good: boolean | null; good_reason: string | null;
  agent_version?: string | null; retries?: number | null;
}
export interface TestResult {
  attempt: number; stage: Stage; command: string; passed: boolean; exit_code: number | null; timed_out: boolean;
  duration_ms: number; stdout: string; stderr: string;
}
export interface RunDetail {
  run: Run; steps: Step[]; tests: TestResult[];
  decisions: { gate: string; approved: boolean; comment: string | null; at: string }[];
  /** What has to be accepted explicitly to approve the change. */
  concerns: string | null;
}
export interface Diff { files: { status: string; path: string }[]; diff: string }

export type RunEvent = { id: number; run_id: string; at: string } & (
  | { type: "state_changed"; from: RunState; to: RunState; reason: string | null }
  | { type: "classified"; assessment: Assessment }
  | { type: "routed"; role: Role; agent: string; model: string | null; reasons: string[]; rejected: string[] }
  | { type: "agent_started"; step_id: string; role: Role; agent: string }
  | { type: "agent_text"; step_id: string; text: string }
  | { type: "agent_thought"; step_id: string; text: string }
  | { type: "agent_tool"; step_id: string; name: string; detail: string }
  | { type: "permission"; step_id: string; action: string; allowed: boolean; reason: string }
  | { type: "agent_finished"; step_id: string; role: Role; agent: string; ok: boolean; duration_ms: number; usage: Usage; cost: Cost; error: string | null }
  | { type: "test_started"; stage: Stage; command: string }
  | { type: "verified"; status: VerificationStatus; summary: string; concerns: string[] }
  | { type: "test_finished"; stage: Stage; command: string; passed: boolean; exit_code: number | null; timed_out: boolean; duration_ms: number }
  | { type: "reviewed"; verdict: Review["verdict"]; findings: number; independent: boolean }
  | { type: "decision"; gate: string; approved: boolean; comment: string | null }
  | { type: "note"; message: string }
  | { type: "warning"; message: string }
);

export interface CostRow {
  name: string; steps: number; reported_usd: number; estimated_usd: number; unpriced_steps: number;
  input_tokens: number; output_tokens: number;
}
export interface Stats {
  runs: number; completed_runs: number;
  by_agent: CostRow[]; by_provider: CostRow[]; by_role: CostRow[]; by_run: CostRow[];
  agents: { agent: string; steps: number; success_rate: number; average_duration_ms: number | null }[];
  outcomes: { agent: string; role: string; kind: string; steps: number; judged: number; good: number }[];
  context: { role: string; steps: number; prompt_tokens: number; input_tokens: number; cached_tokens: number }[];
  usd_per_completed_run: number | null; sessions_per_completed_run: number | null;
  first_attempt_failure_rate: number | null; review_defect_rate: number | null; acceptance_rate: number | null;
}

export interface Quota {
  account: string; window: string; used_percent: number | null; limited: boolean;
  resets_at: string | null; observed_at: string; source: string;
}

export interface AgentInfo {
  adapter: string; enabled: boolean; model: string | null; provider: string | null; cost_tier: string;
  strength: number; capabilities: string[];
  probe: { available: boolean; version: string | null; auth: "ready" | "missing" | "unknown"; detail: string } | null;
}
export interface ConfigInfo {
  directory: string; default_profile: string;
  profiles: Record<string, { description: string }>;
  providers: Record<string, { base_url: string; api_key_env: string | null; api_key_set: boolean | null; streaming: boolean; tools: boolean }>;
  untrusted: string | null; file: string; text: string;
}
export interface Check { area: string; name: string; status: "ok" | "warning" | "problem"; detail: string; fix: string | null }
export type Choice = { choice: "approve"; accept_concerns?: boolean; pull_request?: boolean } | { choice: "reject"; comment?: string } | { choice: "request_changes"; comment: string };
