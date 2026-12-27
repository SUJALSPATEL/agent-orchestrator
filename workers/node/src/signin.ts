/**
 * Looks after the sign-in of an isolated agent. Runs in containers of its own, without a
 * network and without anything that an agent has started.
 *
 *     node signin.ts keep NEW OLD         stores a renewed sign-in, if it is one
 *     node signin.ts scan FOLDER FILE...  says whether secrets of FILE are below FOLDER
 *
 * Agents can write to the copy that they work with. So whatever comes back is checked
 * before later sessions use it. Never prints any part of a sign-in.
 */
import { chmodSync, closeSync, constants, fstatSync, openSync, readFileSync, readdirSync, renameSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

type Json = Record<string, unknown>;

const LARGEST = 64 * 1024;
const TOKENS = ["id_token", "access_token", "refresh_token"];

/** Follows no link: those would lead to files of this container. */
function read(path: string): Json {
  const file = openSync(path, constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0));
  try {
    const about = fstatSync(file);
    if (!about.isFile() || about.size > LARGEST) throw new Error("it is not an ordinary file");
    const value: unknown = JSON.parse(readFileSync(file, "utf8"));
    if (typeof value !== "object" || value === null || Array.isArray(value)) throw new Error("it is not a sign-in");
    return value as Json;
  } finally {
    closeSync(file);
  }
}

/** Object keys may come in any order. */
function canonical(value: unknown): string {
  if (typeof value !== "object" || value === null) return JSON.stringify(value) ?? "null";
  if (Array.isArray(value)) return `[${value.map(canonical).join()}]`;
  const entries = Object.entries(value).sort(([a], [b]) => (a < b ? -1 : 1));
  return `{${entries.map(([key, inner]) => `${JSON.stringify(key)}:${canonical(inner)}`).join()}}`;
}

/** Everything that renewing leaves as it is, such as the kind of sign-in and the account. */
function identity(signIn: Json): string {
  const { last_refresh: _, tokens, ...rest } = signIn;
  const kept = Object.entries((tokens ?? {}) as Json).filter(([name]) => !TOKENS.includes(name));
  return canonical({ ...rest, tokens: Object.fromEntries(kept) });
}

/** Why `next` is not a renewal of `current`, or nothing if it is. */
export function objection(current: Json, next: Json): string | undefined {
  if (identity(current) !== identity(next)) return "it is for another account or of another kind";
  const tokens = (next["tokens"] ?? {}) as Json;
  if (TOKENS.some((name) => typeof tokens[name] !== "string" || tokens[name] === "")) return "tokens are missing";
  const [before, after] = [current, next].map((signIn) => Date.parse(String(signIn["last_refresh"])));
  if (!(after! >= before!)) return "it is older";
  if (after! > Date.now() + 86_400_000) return "it is from the future";
  return undefined;
}

export function keep(from: string, to: string): string {
  const current = read(to);
  let next: Json;
  try {
    next = read(from);
  } catch (error) {
    return `refused: ${error instanceof SyntaxError ? "it is not a sign-in" : (error as Error).message}`;
  }
  if (canonical(current) === canonical(next)) return "unchanged";
  const problem = objection(current, next);
  if (problem) return `refused: ${problem}`;
  // Either the old or the new one is there, whatever happens in between.
  const draft = join(dirname(to), ".renewed");
  writeFileSync(draft, JSON.stringify(next), { mode: 0o600 });
  chmodSync(draft, 0o600);
  renameSync(draft, to);
  return "renewed";
}

/**
 * Pieces by which a secret is recognized. A database or a line break may divide it. The
 * first part of a JWT is the same for everybody, so it says nothing.
 */
export function pieces(signIn: Json): string[] {
  const secrets: string[] = [];
  const collect = (value: unknown, name: string): void => {
    if (typeof value === "object" && value !== null) {
      for (const [key, inner] of Object.entries(value)) collect(inner, key);
    } else if (typeof value === "string" && /token|key|secret/i.test(name) && value.length >= 20) {
      const parts = value.split(".");
      secrets.push(...(parts.length === 3 ? parts.slice(1) : [value]));
    }
  };
  collect(signIn, "");
  const plain = secrets.flatMap((secret) => {
    const size = Math.min(40, secret.length);
    return Array.from({ length: Math.floor(secret.length / size) }, (_, n) => secret.slice(n * size, (n + 1) * size));
  });
  const encoded = secrets.map((secret) => Buffer.from(secret).toString("base64").slice(0, 40));
  return [...new Set([...plain, ...encoded])];
}

/** How many files below `folder` contain one of `needles`. */
export function scan(folder: string, needles: string[]): number {
  const wanted = needles.map((needle) => Buffer.from(needle));
  let found = 0;
  for (const entry of readdirSync(folder, { withFileTypes: true })) {
    const path = join(folder, entry.name);
    if (entry.isDirectory()) {
      found += scan(path, needles);
    } else if (entry.isSymbolicLink() || entry.isFile()) {
      if (needles.some((needle) => entry.name.includes(needle))) found += 1;
      else if (entry.isFile()) {
        const content = readFileSync(path);
        if (wanted.some((needle) => content.includes(needle))) found += 1;
      }
    }
  }
  return found;
}

if (import.meta.main) {
  const [action, first, ...others] = process.argv.slice(2);
  if (action === "keep" && first && others[0]) {
    console.log(keep(first, others[0]));
  } else if (action === "scan" && first && others.length > 0) {
    const needles = others.flatMap((file) => {
      const found = pieces(read(file));
      if (found.length === 0) throw new Error("a sign-in without secrets cannot be looked for");
      return found;
    });
    const count = scan(first, needles);
    console.log(count === 0 ? "clean" : `found in ${count} files`);
  } else {
    throw new Error("usage: signin.ts keep NEW OLD | scan FOLDER FILE...");
  }
}
