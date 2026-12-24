import { describe, expect, test } from "vitest";
import { cost, needsAcceptance, parseDiff, percent, phases, status, timeline } from "./logic";
import type { RunEvent, Verification } from "./types";

const event = (id: number, rest: object) => ({ id, run_id: "r", at: "", ...rest }) as RunEvent;

test("unknown and estimated costs are not presented as charges", () => {
  expect(cost({ kind: "unknown" })).toBe("Not known");
  expect(cost({ kind: "estimated", usd: 0.0123 })).toBe("$0.0123 est.");
  expect(cost({ kind: "reported", usd: 2 })).toBe("$2.00");
  expect(percent(null)).toBe("No data yet");
});

test("an interrupted run does not look like it is progressing", () => {
  expect(status({ state: "testing", interrupted: true })).toEqual({ label: "Interrupted", tone: "bad" });
  expect(status({ state: "awaiting_final_approval", interrupted: false }).tone).toBe("wait");
});

test("open concerns have to be accepted before integrating", () => {
  const v = (status: Verification["status"], blocking = false) => ({
    status, summary: "", new_failures: [], remaining_failures: [], fixed: [], flaky: [],
    concerns: [{ kind: "test_changed", path: "a", message: "", blocking }],
  }) satisfies Verification;
  const run = (verification: Verification | null, combined: Verification | null = null) =>
    needsAcceptance({ verification, combined: combined && { target_commit: "t", commit: "c", verification: combined } });
  expect([run(null), run(v("passed")), run(v("pre_existing_failures"))]).toEqual([false, false, false]);
  expect([run(v("passed", true)), run(v("compromised")), run(v("passed"), v("flaky"))]).toEqual([true, true, true]);
});

test("the timeline joins streamed text per step and hides routine approvals", () => {
  const entries = timeline([
    event(1, { type: "agent_text", step_id: "a", text: "Hel" }),
    event(2, { type: "agent_text", step_id: "a", text: "lo" }),
    event(3, { type: "permission", step_id: "a", action: "read x", allowed: true, reason: "" }),
    event(4, { type: "permission", step_id: "a", action: "git push", allowed: false, reason: "" }),
    event(5, { type: "agent_text", step_id: "b", text: "Next" }),
  ]);
  expect(entries.map((e) => (e.kind === "event" ? e.event.type : e.text))).toEqual(["Hello", "permission", "Next"]);
});

test("phases count repeated visits", () => {
  const go = (id: number, to: string) => event(id, { type: "state_changed", from: "created", to, reason: null });
  expect(phases([go(1, "testing"), go(2, "repairing"), go(3, "testing")])).toEqual([
    { state: "testing", visits: 2 },
    { state: "repairing", visits: 1 },
  ]);
});

describe("diff parsing", () => {
  test("numbers lines and does not mistake content for headers", () => {
    const [file, second] = parseDiff(
      "diff --git a/a b.txt b/a b.txt\nindex 1..2 100644\n--- a/a b.txt\n+++ b/a b.txt\n@@ -1,2 +1,2 @@ fn\n keep\n--- old\n+++ new\n\\ No newline at end of file\ndiff --git a/x.png b/x.png\nBinary files differ\n",
    );
    expect(file).toMatchObject({ path: "a b.txt", added: 1, removed: 1 });
    expect(file?.lines[2]).toEqual({ kind: "remove", text: "-- old", old: 2 });
    expect(file?.lines[3]).toEqual({ kind: "add", text: "++ new", new: 2 });
    expect(second).toMatchObject({ path: "x.png", lines: [{ kind: "meta" }] });
  });
  test("an empty diff has no files", () => expect(parseDiff("")).toEqual([]));
});
