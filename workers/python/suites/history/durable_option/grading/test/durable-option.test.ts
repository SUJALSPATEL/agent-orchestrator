import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { afterEach, beforeEach, expect, it } from "vitest";

import { createSkimroom } from "../src/index.js";
import { ContentExpiredError, ContentLimitError } from "../src/storage/content-store.js";
import { DurableContentStore } from "../src/storage/durable-content-store.js";

let directory = "";
beforeEach(() => {
  directory = mkdtempSync(join(tmpdir(), "skimroom-option-"));
});
afterEach(() => {
  rmSync(directory, { recursive: true, force: true });
});

it("hands the other options under `durable` to the store", async () => {
  let time = 1_000_000;
  const { storage } = createSkimroom({
    storage: {
      durable: { directory, maxEntryBytes: 16, defaultTtlMs: 100, now: () => time },
    },
  });
  if (storage === undefined) throw new Error("there is no store");
  await expect(async () => storage.put("x".repeat(17))).rejects.toThrow(ContentLimitError);
  const { reference } = await storage.put("short");
  time += 99;
  expect((await storage.get(reference)).content).toBe("short");
  time += 2;
  await expect(async () => storage.get(reference)).rejects.toThrow(ContentExpiredError);
});

it("still uses a store that is passed", () => {
  const store = new DurableContentStore({ directory });
  expect(createSkimroom({ storage: store }).storage).toBe(store);
});

// Types are gone at run time, so only the compiler can tell whether one is exported.
it("exports the type SkimroomStorageOptions for the new form", () => {
  const name = "storage-options-usage";
  const file = resolve("test", `${name}.ts`);
  const project = resolve(`${name}.json`);
  try {
    writeFileSync(
      file,
      `import { createSkimroom, type SkimroomStorageOptions } from "../src/index.js";
const storage: SkimroomStorageOptions = { durable: { directory: "d", maxEntries: 5 } };
export const start = () => createSkimroom({ storage });
`,
    );
    writeFileSync(
      project,
      JSON.stringify({ extends: "./tsconfig.json", include: [], files: [`test/${name}.ts`] }),
    );
    const compiler = resolve("node_modules/typescript/lib/tsc.js");
    const result = spawnSync(process.execPath, [compiler, "--noEmit", "-p", project], {
      encoding: "utf8",
      timeout: 100_000,
    });
    expect(result.error).toBeUndefined();
    // Whatever it may say about other files is not the question here.
    expect(result.stdout.split("\n").filter((line) => line.includes(name))).toEqual([]);
  } finally {
    rmSync(file, { force: true });
    rmSync(project, { force: true });
  }
}, 120_000);
