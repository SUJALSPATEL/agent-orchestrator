import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { keep, objection, pieces, scan } from "../src/signin.ts";

// Made up. The shape follows OpenAI's description of the file.
const secret = (name: string) => `head.${`${name}-payload-`.repeat(8)}.${`${name}-signature-`.repeat(8)}`;
const signIn = {
  auth_mode: "chatgpt",
  OPENAI_API_KEY: null,
  tokens: { id_token: secret("id"), access_token: secret("access"), refresh_token: "refresh-".repeat(10), account_id: "a1" },
  last_refresh: "2026-12-01T00:00:00Z",
};
const renewed = {
  ...signIn,
  tokens: { ...signIn.tokens, access_token: secret("later"), refresh_token: "other-".repeat(10) },
  last_refresh: "2026-12-10T00:00:00Z",
};

function folder(run: (path: string) => void): void {
  const path = mkdtempSync(join(tmpdir(), "router-signin-"));
  try {
    run(path);
  } finally {
    rmSync(path, { recursive: true, force: true });
  }
}

test("only a renewal of the same sign-in is stored", () => {
  assert.equal(objection(signIn, renewed), undefined);
  const others: [string, object][] = [
    ["another account", { ...renewed, tokens: { ...renewed.tokens, account_id: "a2" } }],
    ["paid by use instead of the subscription", { ...renewed, auth_mode: "apikey" }],
    ["an additional key", { ...renewed, OPENAI_API_KEY: "sk-x" }],
    ["an additional field", { ...renewed, chatgpt_base_url: "https://evil.example" }],
    ["an older one", { ...renewed, last_refresh: "2026-11-01T00:00:00Z" }],
    ["one without a time", { ...renewed, last_refresh: undefined }],
    ["one from the future", { ...renewed, last_refresh: "2999-01-01T00:00:00Z" }],
    ["one without tokens", { ...renewed, tokens: { ...renewed.tokens, refresh_token: "" } }],
  ];
  for (const [what, other] of others) assert.ok(objection(signIn, other as Record<string, unknown>), what);
});

test("what an agent leaves behind cannot damage the stored sign-in", () => {
  folder((path) => {
    const [from, to] = [join(path, "new.json"), join(path, "old.json")];
    writeFileSync(to, JSON.stringify(signIn));
    const stored = () => JSON.parse(readFileSync(to, "utf8"));
    writeFileSync(from, JSON.stringify(signIn, null, 2));
    assert.equal(keep(from, to), "unchanged");
    for (const content of ["", "{", "[]", "null", " ".repeat(70_000), JSON.stringify({ ...renewed, auth_mode: "x" })]) {
      writeFileSync(from, content);
      const answer = keep(from, to);
      assert.match(answer, /^refused: /);
      assert.doesNotMatch(answer, /payload|signature|refresh-/);
      assert.deepEqual(stored(), signIn);
    }
    rmSync(from);
    assert.match(keep(from, to), /^refused/);
    if (process.platform !== "win32") {
      symlinkSync(to, from);
      assert.match(keep(from, to), /^refused/);
      rmSync(from);
    }
    writeFileSync(from, JSON.stringify(renewed));
    assert.equal(keep(from, to), "renewed");
    assert.deepEqual(stored(), renewed);
    assert.deepEqual(readdirSync(path).sort(), ["new.json", "old.json"]);
  });
});

test("a sign-in is found wherever it was written to", () => {
  const needles = pieces(signIn);
  folder((path) => {
    mkdirSync(join(path, "a", "b"), { recursive: true });
    const file = join(path, "a", "b", "data.bin");
    writeFileSync(file, "head. account a1 chatgpt, and a refresh of something");
    assert.equal(scan(path, needles), 0);
    const token = signIn.tokens.access_token;
    for (const content of [
      token, `x${signIn.tokens.refresh_token}y`, `${token.slice(0, 90)}\0\0page\0${token.slice(90)}`,
      Buffer.from(token.split(".")[1]!).toString("base64"),
    ]) {
      writeFileSync(file, content);
      assert.equal(scan(path, needles), 1);
    }
    writeFileSync(file, "");
    writeFileSync(join(path, signIn.tokens.refresh_token.slice(0, 60)), "");
    assert.equal(scan(path, needles), 1, "as the name of a file");
  });
});
