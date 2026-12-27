/**
 * Condenses the output of a check with Skimroom, if the user has configured it.
 * `node skimroom.ts <package>` reads the output from standard input. The
 * original stays with the host, which tells agents where to find it.
 */
import { isAbsolute, join } from "node:path";
import { text } from "node:stream/consumers";
import { pathToFileURL } from "node:url";

interface Skimroom {
  createSkimroom(options: object): {
    optimize(input: object): Promise<{ optimizedContent: string; changed: boolean }>;
  };
  InMemoryContentStore: new () => object;
}

export async function condense(library: Skimroom, content: string): Promise<string> {
  const skimroom = library.createSkimroom({ storage: new library.InMemoryContentStore() });
  const { optimizedContent, changed } = await skimroom.optimize({ content, contentType: "log" });
  if (!changed) return content;
  // The store ends with this process, so its references lead nowhere.
  return optimizedContent.replace(/\n?\[skimroom: full original retained at [^\]\n]*\]/g, "");
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const place = process.argv[2] ?? "skimroom";
  const target = isAbsolute(place) ? pathToFileURL(join(place, "dist", "index.js")).href : place;
  const library = (await import(target)) as Skimroom;
  process.stdout.write(await condense(library, await text(process.stdin)));
}
