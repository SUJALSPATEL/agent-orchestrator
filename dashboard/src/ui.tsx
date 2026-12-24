import { useState, type ReactNode } from "react";
import { dollars, status, type Tone } from "./logic";
import type { CostRow, Run } from "./types";

export function Badge({ tone, children }: { tone: Tone; children: ReactNode }) {
  return <span className={`badge ${tone}`}><i aria-hidden="true" />{children}</span>;
}

export function RunStatus({ run }: { run: Pick<Run, "state" | "interrupted"> }) {
  const { label, tone } = status(run);
  return <Badge tone={tone}>{label}</Badge>;
}

export function Panel({ title, action, children }: { title: string; action?: ReactNode; children: ReactNode }) {
  return (
    <section className="panel">
      <header><h2>{title}</h2>{action}</header>
      {children}
    </section>
  );
}

export function Problem({ message }: { message: string | undefined }) {
  return message ? <p className="problem" role="alert">{message}</p> : null;
}

export const Empty = ({ children }: { children: ReactNode }) => <p className="empty">{children}</p>;

/** A button for an action that takes time and may fail. */
export function Action({ run, children, kind = "", disabled = false }: {
  run: () => Promise<unknown>; children: ReactNode; kind?: "primary" | "danger" | ""; disabled?: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const click = async () => {
    setBusy(true);
    setError(undefined);
    try {
      await run();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <>
      <button type="button" className={kind} disabled={busy || disabled} onClick={click}>{busy ? "Working..." : children}</button>
      <Problem message={error} />
    </>
  );
}

export function RunList({ runs }: { runs: Run[] }) {
  return (
    <ul className="runs">
      {runs.map((run) => (
        <li key={run.id}>
          <a href={`#/runs/${run.id}`}>
            <span className="task">{run.request.task}</span>
            <RunStatus run={run} />
            <span className="meta">{repoName(run.request.repo)}</span>
            <time dateTime={run.created_at}>{new Date(run.created_at).toLocaleString([], { dateStyle: "medium", timeStyle: "short" })}</time>
          </a>
        </li>
      ))}
    </ul>
  );
}

export const repoName = (path: string) => path.split(/[\\/]/).filter(Boolean).at(-1) ?? path;

/** Costs with a bar for the total. Charges and estimates stay in separate columns. */
export function CostTable({ rows, label }: { rows: CostRow[]; label: string }) {
  if (rows.length === 0) return <Empty>Costs appear here after the first run.</Empty>;
  const total = (row: CostRow) => row.reported_usd + row.estimated_usd;
  const largest = Math.max(...rows.map(total));
  return (
    <div className="scroll">
      <table>
        <thead><tr><th>{label}</th><th className="bar-column" aria-label="Share" /><th>Charged</th><th>Estimated</th><th>Steps</th><th>No price</th></tr></thead>
        <tbody>
          {rows.map((row) => (
            <tr key={row.name}>
              <th scope="row">{row.name}</th>
              <td className="bar-column"><div className="bar" style={{ width: largest > 0 ? `${(total(row) / largest) * 100}%` : 0 }} /></td>
              <td>{dollars(row.reported_usd)}</td><td>{dollars(row.estimated_usd)}</td><td>{row.steps}</td><td>{row.unpriced_steps}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
