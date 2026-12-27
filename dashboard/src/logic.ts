/** Presentation logic without React, so that it can be tested directly. */
import type { Cost, Quota, Run, RunEvent, RunState, Stage, VerificationStatus } from "./types";

export type Tone = "good" | "bad" | "wait" | "live" | "quiet";

export const isWaiting = (state: RunState) => state.startsWith("awaiting_");
export const isStopped = (state: RunState) => ["needs_attention", "failed", "cancelled"].includes(state);
export const isFinished = (state: RunState) => state === "completed" || state === "rejected";
export const isActive = (state: RunState) => !isWaiting(state) && !isStopped(state) && !isFinished(state);

export function status(run: Pick<Run, "state" | "interrupted">): { label: string; tone: Tone } {
  if (run.interrupted) return { label: "Interrupted", tone: "bad" };
  const label = run.state.replaceAll("_", " ").replace(/^./, (c) => c.toUpperCase());
  if (run.state === "completed") return { label, tone: "good" };
  if (run.state === "failed" || run.state === "needs_attention") return { label, tone: "bad" };
  if (isWaiting(run.state)) return { label, tone: "wait" };
  return { label, tone: isActive(run.state) ? "live" : "quiet" };
}

export function duration(ms: number | null): string {
  if (ms === null) return "";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  const seconds = Math.round(ms / 1000);
  return seconds < 60 ? `${seconds} s` : `${Math.floor(seconds / 60)} min ${seconds % 60} s`;
}

export const dollars = (usd: number) => `$${usd.toFixed(usd > 0 && usd < 0.1 ? 4 : 2)}`;

export function statusTone(value: VerificationStatus): Tone {
  if (value === "passed" || value === "fixed") return "good";
  return value === "failed" || value === "regression" || value === "compromised" ? "bad" : "wait";
}

/** Windows of subscriptions that still say something, fullest first. */
export function limits(quota: Quota[], now = Date.now()): { name: string; used: number | null; text: string; tone: Tone }[] {
  const current = quota.filter((q) => (q.resets_at ? Date.parse(q.resets_at) > now : now - Date.parse(q.observed_at) < 15 * 60_000));
  return current
    .map((q) => {
      const used = q.limited ? 100 : q.used_percent;
      return {
        name: `${q.account}, ${q.window.replaceAll("_", " ")}`,
        used,
        text: q.limited ? "used up" : used === null ? "available" : `${Math.round(used)}% used`,
        tone: (q.limited ? "bad" : (used ?? 0) >= 80 ? "wait" : "good") satisfies Tone as Tone,
      };
    })
    .sort((a, b) => (b.used ?? 0) - (a.used ?? 0));
}

export const stageLabel: Record<Stage, string> = {
  baseline: "before any change",
  change: "with the change",
  rerun: "second run",
  original: "with the original tests",
  combined: "with newer commits",
  target: "target branch alone",
};

/** Never presents an estimate as a charge, or an unknown price as zero. */
export function cost(value: Cost): string {
  switch (value.kind) {
    case "reported": return dollars(value.usd);
    case "estimated": return `${dollars(value.usd)} est.`;
    case "subscription": return "Subscription";
    case "unknown": return "Not known";
  }
}

export const percent = (rate: number | null) => (rate === null ? "No data yet" : `${Math.round(rate * 100)}%`);

/** The phases a run has been through, taken from its real events. */
export function phases(events: RunEvent[]): { state: RunState; visits: number }[] {
  const seen = new Map<RunState, number>();
  for (const event of events) {
    if (event.type === "state_changed") seen.set(event.to, (seen.get(event.to) ?? 0) + 1);
  }
  return [...seen].map(([state, visits]) => ({ state, visits }));
}

export type Entry =
  | { kind: "text"; id: number; at: string; text: string }
  | { kind: "thought"; id: number; at: string; text: string }
  | { kind: "event"; id: number; at: string; event: RunEvent };

/** Joins streamed fragments and leaves out events that say nothing new. */
export function timeline(events: RunEvent[]): Entry[] {
  const entries: Entry[] = [];
  let step: string | undefined;
  for (const event of events) {
    if (event.type === "agent_text" || event.type === "agent_thought") {
      const kind = event.type === "agent_text" ? "text" : "thought";
      const last = entries.at(-1);
      if (last?.kind === kind && step === event.step_id) last.text += event.text;
      else entries.push({ kind, id: event.id, at: event.at, text: event.text });
      step = event.step_id;
    } else if (event.type !== "agent_started" && !(event.type === "permission" && event.allowed)) {
      entries.push({ kind: "event", id: event.id, at: event.at, event });
    }
  }
  return entries;
}

export interface DiffFile { path: string; added: number; removed: number; lines: DiffLine[] }
export interface DiffLine { kind: "add" | "remove" | "context" | "hunk" | "meta"; text: string; old?: number; new?: number }

export function parseDiff(diff: string): DiffFile[] {
  const files: DiffFile[] = [];
  let [oldLine, newLine, inHunk] = [0, 0, false];
  for (const text of diff.replace(/\n$/, "").split("\n")) {
    if (text.startsWith("diff --git ")) {
      const path = /^diff --git "?a\/(.*?)"? "?b\/(.*?)"?$/.exec(text)?.[2] ?? text.slice(11);
      files.push({ path, added: 0, removed: 0, lines: [] });
      inHunk = false;
      continue;
    }
    const file = files.at(-1);
    if (!file) continue;
    const hunk = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(text);
    if (hunk) {
      [oldLine, newLine, inHunk] = [Number(hunk[1]), Number(hunk[2]), true];
      file.lines.push({ kind: "hunk", text });
    } else if (!inHunk) {
      if (/^(Binary|new file|deleted file|old mode|new mode)/.test(text)) file.lines.push({ kind: "meta", text });
    } else if (text.startsWith("+")) {
      file.added++;
      file.lines.push({ kind: "add", text: text.slice(1), new: newLine++ });
    } else if (text.startsWith("-")) {
      file.removed++;
      file.lines.push({ kind: "remove", text: text.slice(1), old: oldLine++ });
    } else if (text.startsWith("\\")) {
      file.lines.push({ kind: "meta", text: text.slice(2) });
    } else {
      file.lines.push({ kind: "context", text: text.slice(1), old: oldLine++, new: newLine++ });
    }
  }
  return files;
}
