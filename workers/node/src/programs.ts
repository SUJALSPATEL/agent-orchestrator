import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { delimiter, isAbsolute, join } from "node:path";

const exe = process.platform === "win32" ? ".exe" : "";

/** Finds a native program on PATH. Script shims cannot be started directly. */
export function findProgram(name: string): string | undefined {
  return searchPath((dir) => join(dir, name + exe));
}

/** Finds the native Codex binary inside a global npm installation. */
export function findNpmCodex(): string | undefined {
  const targets: Record<string, [string, string]> = {
    "win32-x64": ["codex-win32-x64", "x86_64-pc-windows-msvc"],
    "win32-arm64": ["codex-win32-arm64", "aarch64-pc-windows-msvc"],
    "darwin-x64": ["codex-darwin-x64", "x86_64-apple-darwin"],
    "darwin-arm64": ["codex-darwin-arm64", "aarch64-apple-darwin"],
    "linux-x64": ["codex-linux-x64", "x86_64-unknown-linux-musl"],
    "linux-arm64": ["codex-linux-arm64", "aarch64-unknown-linux-musl"],
  };
  const target = targets[`${process.platform}-${process.arch}`];
  if (!target) return undefined;
  const inside = join("node_modules", "@openai", target[0], "vendor", target[1], "bin", `codex${exe}`);
  // npm puts packages beside its shims on Windows, and in ../lib elsewhere.
  const roots = process.platform === "win32" ? ["node_modules"] : [join("..", "lib", "node_modules")];
  return searchPath((dir) => join(dir, ...roots, "@openai", "codex", inside));
}

function searchPath(candidate: (dir: string) => string): string | undefined {
  const dirs = (process.env["PATH"] ?? "").split(delimiter).filter((dir) => isAbsolute(dir));
  return dirs.map(candidate).find((path) => existsSync(path));
}

export function capture(program: string, args: string[]): Promise<{ code: number; stdout: string }> {
  return new Promise((resolve) => {
    execFile(program, args, { timeout: 20_000, windowsHide: true }, (error, stdout) => {
      const code = error ? (typeof error.code === "number" ? error.code : 1) : 0;
      resolve({ code, stdout });
    }).stdin?.end();
  });
}

export function stringOption(options: Record<string, unknown> | undefined, name: string): string | undefined {
  const value = options?.[name];
  return typeof value === "string" && value !== "" ? value : undefined;
}
