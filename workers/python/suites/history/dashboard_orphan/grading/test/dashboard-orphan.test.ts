import { spawn, type ChildProcess } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { expect, it } from "vitest";

import { runDashboardCommand } from "../src/dashboard/cli.js";
import { checkLock, lockFilePath } from "../src/dashboard/lifecycle.js";

// A real process, so that every way of stopping it counts: by its handle, by its number,
// together with its group, or with a program of the system.
it("leaves no process behind when a background start gives up", async () => {
  const lockDirectory = mkdtempSync(join(tmpdir(), "skimroom-orphan-"));
  const started: ChildProcess[] = [];
  const spawnChild = ((_command: string, _args: string[], options: object) => {
    const child = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], {
      ...options,
      windowsHide: true,
    });
    started.push(child);
    return child;
  }) as unknown as typeof spawn;
  const errors: string[] = [];
  try {
    const code = await runDashboardCommand(
      ["start", "--port", "0"],
      { write: () => undefined, writeError: (message) => errors.push(message) },
      { lockDirectory, spawnChild, cliEntrypoint: "cli.js" },
    );
    expect(code).toBe(1);
    expect(errors.join("")).toContain("did not become ready");

    expect(started.length).toBeGreaterThan(0);
    const alive = (): boolean =>
      started.some((child) => child.exitCode === null && child.signalCode === null);
    for (let waited = 0; alive() && waited < 5_000; waited += 50) {
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    expect(alive(), "the process still runs").toBe(false);
    expect((await checkLock(lockFilePath(lockDirectory))).kind).not.toBe("running");
  } finally {
    for (const child of started) child.kill("SIGKILL");
    rmSync(lockDirectory, { recursive: true, force: true });
  }
}, 30_000);
