import { useState, type FormEvent } from "react";
import { api, useEvents, useResource } from "../api";
import { dollars, isActive, isWaiting, limits, percent } from "../logic";
import type { AgentInfo, Check, ConfigInfo, Quota, Run, Stats } from "../types";
import { Badge, CostTable, Empty, Panel, Problem, RunList } from "../ui";

const ROLES = ["reviewer", "explorer", "planner", "general", "implementer"];

function NewRun({ config, agents }: { config: ConfigInfo; agents: Record<string, AgentInfo> }) {
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const submit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    const value = (name: string) => String(form.get(name) ?? "").trim() || null;
    setBusy(true);
    setError(undefined);
    try {
      const limit = value("max_cost_usd");
      const run = await api<Run>("/runs", "POST", {
        task: value("task") ?? "", repo: value("repo"), profile: value("profile"), role: value("role"),
        agent: value("agent"), max_cost_usd: limit === null ? null : Number(limit),
        complexity: value("complexity"), risk: value("risk"), plan: form.has("plan"), review: form.has("review"),
      });
      location.hash = `#/runs/${run.id}`;
    } catch (e) {
      setError((e as Error).message);
      setBusy(false);
    }
  };
  const enabled = Object.entries(agents).filter(([, agent]) => agent.enabled).map(([id]) => id);
  return (
    <form className="new-run" onSubmit={submit}>
      <label className="wide">Task<textarea name="task" required rows={3} placeholder="Describe the change and how you will know it works" /></label>
      <label className="wide">Repository<input name="repo" defaultValue={config.directory} spellCheck={false} /></label>
      <label>Profile
        <select name="profile" defaultValue={config.default_profile}>
          {Object.entries(config.profiles).map(([id, p]) => <option key={id} value={id} title={p.description}>{id}</option>)}
        </select>
      </label>
      <label>Workflow
        <select name="role"><option value="">Complete</option>{ROLES.map((r) => <option key={r} value={r}>Only {r}</option>)}</select>
      </label>
      <label>Agent
        <select name="agent"><option value="">Chosen by policy</option>{enabled.map((id) => <option key={id}>{id}</option>)}</select>
      </label>
      {(["complexity", "risk"] as const).map((name) => (
        <label key={name}>{name === "risk" ? "Risk" : "Complexity"}
          <select name={name}><option value="">Assessed</option>{["low", "medium", "high"].map((l) => <option key={l}>{l}</option>)}</select>
        </label>
      ))}
      <label>Cost limit (USD)<input name="max_cost_usd" type="number" min="0.01" step="0.01" placeholder="None" /></label>
      <label className="check"><input name="plan" type="checkbox" /> Plan first</label>
      <label className="check"><input name="review" type="checkbox" /> Always review</label>
      <button className="primary" disabled={busy || enabled.length === 0}>{busy ? "Starting..." : "Start run"}</button>
      {enabled.length === 0 && <p className="hint">No agents are enabled. Enable one under <a href="#/settings">Settings</a>.</p>}
      <Problem message={error} />
    </form>
  );
}

function Limits({ quota }: { quota: Quota[] }) {
  const shown = limits(quota);
  if (shown.length === 0) return <Empty>Known after a run, or with <code>router quota</code>.</Empty>;
  return (
    <div className="scroll"><table>
      <tbody>{shown.map((l) => (
        <tr key={l.name}>
          <th scope="row">{l.name}</th>
          <td className="bar-column">{l.used !== null && <div className="track"><div className="bar" style={{ width: `${Math.min(100, l.used)}%` }} /></div>}</td>
          <td><Badge tone={l.tone}>{l.text}</Badge></td>
        </tr>
      ))}</tbody>
    </table></div>
  );
}

export function Overview() {
  const runs = useResource<Run[]>("/runs?limit=100");
  const stats = useResource<Stats>("/stats");
  const config = useResource<ConfigInfo>("/config");
  const agents = useResource<Record<string, AgentInfo>>("/agents");
  const health = useResource<Check[]>("/doctor");
  const quota = useResource<Quota[]>("/quota");
  useEvents(undefined, (events) => {
    if (events.some((e) => e.type === "state_changed")) runs.reload();
    if (events.some((e) => e.type === "agent_finished" || e.type === "decision")) {
      stats.reload();
      quota.reload();
    }
  });
  const all = runs.data ?? [];
  const waiting = all.filter((r) => isWaiting(r.state));
  const active = all.filter((r) => isActive(r.state));
  const recent = all.filter((r) => !isWaiting(r.state) && !isActive(r.state)).slice(0, 8);
  const problems = health.data?.filter((c) => c.status === "problem") ?? [];
  const s = stats.data;
  return (
    <>
      <h1>Overview</h1>
      <Problem message={runs.error ?? stats.error} />
      {problems.length > 0 && (
        <p className="problem">{problems[0]?.name}: {problems[0]?.detail}. <a href="#/health">See all checks</a></p>
      )}
      {waiting.length > 0 && <Panel title="Waiting for you"><RunList runs={waiting} /></Panel>}
      <Panel title="New run">
        {config.data && agents.data ? <NewRun config={config.data} agents={agents.data} /> : (config.error ?? agents.error) ? <Problem message={config.error ?? agents.error} /> : <Empty>Checking agents...</Empty>}
      </Panel>
      <Panel title="In progress">
        {active.length > 0 ? <RunList runs={active} /> : <Empty>Nothing is running.</Empty>}
      </Panel>
      <Panel title="Recent" action={<a href="#/history">All runs</a>}>
        {recent.length > 0 ? <RunList runs={recent} /> : <Empty>Finished runs appear here.</Empty>}
      </Panel>
      <Panel title="Subscription limits"><Limits quota={quota.data ?? []} /></Panel>
      {s && (
        <>
          <dl className="figures">
            <div><dt>Completed</dt><dd>{s.completed_runs} of {s.runs}</dd></div>
            <div><dt>Agent sessions per completed run</dt><dd>{s.sessions_per_completed_run?.toFixed(1) ?? "No data yet"}</dd></div>
            <div><dt>Known cost per completed run</dt><dd>{s.usd_per_completed_run === null ? "No data yet" : dollars(s.usd_per_completed_run)}</dd></div>
            <div><dt>First checks failed</dt><dd>{percent(s.first_attempt_failure_rate)}</dd></div>
            <div><dt>Reviews asking for changes</dt><dd>{percent(s.review_defect_rate)}</dd></div>
            <div><dt>Accepted by you</dt><dd>{percent(s.acceptance_rate)}</dd></div>
          </dl>
          <Panel title="Cost by provider"><CostTable rows={s.by_provider} label="Provider" /></Panel>
          <Panel title="Cost by role"><CostTable rows={s.by_role} label="Role" /></Panel>
        </>
      )}
    </>
  );
}
