import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

import { afterEach, beforeEach, expect, it } from "vitest";

import { VERSION } from "../src/version.js";

let directory = "";
beforeEach(() => {
  directory = mkdtempSync(join(tmpdir(), "skimroom-link-"));
});
afterEach(() => {
  rmSync(directory, { recursive: true, force: true });
});

function start(program: string): { status: number | null; stdout: string; stderr: string } {
  return spawnSync(
    process.execPath,
    [resolve("node_modules/tsx/dist/cli.mjs"), program, "--version"],
    { encoding: "utf8", timeout: 30_000 },
  );
}

// This is what npm creates: `bin/skimroom` leads to the file itself.
it("runs when it is started through a link to the file", (context) => {
  const link = join(directory, "skimroom");
  try {
    symlinkSync(resolve("src/cli.ts"), link, "file");
  } catch (error) {
    // Windows wants a privilege for links to files. npm does not create them there.
    if (process.platform === "win32") context.skip();
    throw error;
  }
  const result = start(link);
  expect(result.stderr).toBe("");
  expect(result.stdout.trim()).toBe(VERSION);
}, 40_000);

it("still runs when it is started directly", () => {
  const result = start(resolve("src/cli.ts"));
  expect(result.stdout.trim()).toBe(VERSION);
  expect(result.status).toBe(0);
}, 40_000);

it("does nothing when it is only imported", () => {
  const program = join(directory, "program.mts");
  const cli = pathToFileURL(resolve("src/cli.ts")).href;
  writeFileSync(program, `await import(${JSON.stringify(cli)});\nconsole.log("imported");\n`);
  const result = start(program);
  expect(result.stderr).toBe("");
  expect(result.stdout.trim()).toBe("imported");
  expect(result.status).toBe(0);
}, 40_000);
