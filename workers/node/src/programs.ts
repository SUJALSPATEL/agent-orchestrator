import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { delimiter, dirname, isAbsolute, join } from "node:path";

const exe = process.platform === "win32" ? ".exe" : "";

/** Finds a native program on PATH. Script shims cannot be started directly. */
export function findProgram(name: string): string | undefined {
  return searchPath((dir) => join(dir, name + exe));
}

/** Name of Codex's platform package, and where the binary is inside it. */
function codexPackage(): { name: string; binary: string } | undefined {
  const targets: Record<string, string> = {
    "win32-x64": "x86_64-pc-windows-msvc",
    "win32-arm64": "aarch64-pc-windows-msvc",
    "darwin-x64": "x86_64-apple-darwin",
    "darwin-arm64": "aarch64-apple-darwin",
    "linux-x64": "x86_64-unknown-linux-musl",
    "linux-arm64": "aarch64-unknown-linux-musl",
  };
  const platform = `${process.platform}-${process.arch}`;
  const target = targets[platform];
  return target ? { name: `codex-${platform}`, binary: join("vendor", target, "bin", `codex${exe}`) } : undefined;
}

/** The binary that came with the SDK, if it was installed. */
export function bundledCodex(): string | undefined {
  const own = codexPackage();
  if (!own) return undefined;
  try {
    const sdk = createRequire(import.meta.url).resolve("@openai/codex-sdk");
    const codex = createRequire(sdk).resolve("@openai/codex/package.json");
    return join(dirname(createRequire(codex).resolve(`@openai/${own.name}/package.json`)), own.binary);
  } catch {
    return undefined;
  }
}

/** Whether the SDK brought its own Claude Code, which installations may skip. */
export function hasBundledClaude(): boolean {
  try {
    const sdk = createRequire(import.meta.url).resolve("@anthropic-ai/claude-agent-sdk");
    // Beside the SDK, or where npm puts packages that several others share.
    const name = `@anthropic-ai/claude-agent-sdk-${process.platform}-${process.arch}`;
    const folders = createRequire(sdk).resolve.paths(name) ?? [];
    return folders.some((folder) => existsSync(join(folder, name)) || existsSync(join(folder, `${name}-musl`)));
  } catch {
    return false;
  }
}

/** Finds the native Codex binary inside a global npm installation. */
export function findNpmCodex(): string | undefined {
  const own = codexPackage();
  if (!own) return undefined;
  const inside = join("node_modules", "@openai", own.name, own.binary);
  // npm puts packages beside its shims on Windows, and in ../lib elsewhere.
  const roots = process.platform === "win32" ? ["node_modules"] : [join("..", "lib", "node_modules")];
  return searchPath((dir) => join(dir, ...roots, "@openai", "codex", inside));
}

function searchPath(candidate: (dir: string) => string): string | undefined {
  const dirs = (process.env["PATH"] ?? "").split(delimiter).filter((dir) => isAbsolute(dir));
  return dirs.map(candidate).find((path) => existsSync(path));
}

export function capture(program: string, args: string[]): Promise<{ code: number; stdout: string; stderr: string }> {
  return new Promise((resolve) => {
    execFile(program, args, { timeout: 20_000, windowsHide: true }, (error, stdout, stderr) => {
      const code = error ? (typeof error.code === "number" ? error.code : 1) : 0;
      resolve({ code, stdout, stderr });
    }).stdin?.end();
  });
}

export function stringOption(options: Record<string, unknown> | undefined, name: string): string | undefined {
  const value = options?.[name];
  return typeof value === "string" && value !== "" ? value : undefined;
}
