import { useEffect, useState } from "react";
import { api, useResource } from "../api";
import { duration, status } from "../logic";
import type { AgentInfo, Check, ConfigInfo, Run, Stats } from "../types";
import { Action, Badge, CostTable, Empty, Panel, Problem, RunList } from "../ui";

export function History() {
  const runs = useResource<Run[]>("/runs?limit=1000");
  const stats = useResource<Stats>("/stats");
  const [filter, setFilter] = useState("");
  const words = filter.toLowerCase().split(/\s+/).filter(Boolean);
  const shown = runs.data?.filter((run) => {
    const text = `${run.request.task} ${run.request.repo} ${status(run).label} ${run.id}`.toLowerCase();
    return words.every((word) => text.includes(word));
  });
  const names = new Map(runs.data?.map((run) => [run.id, run.request.task.split("\n")[0]?.slice(0, 60) ?? run.id]));
  return (
    <>
      <h1>History</h1>
      <Problem message={runs.error} />
      <label>Filter by task, repository or state<input type="search" value={filter} onChange={(e) => setFilter(e.target.value)} /></label>
      <Panel title="Runs">{shown?.length ? <RunList runs={shown} /> : <Empty>{runs.data ? "No runs match." : "Loading..."}</Empty>}</Panel>
      {stats.data && <Panel title="Cost by run"><CostTable label="Run" rows={stats.data.by_run.map((r) => ({ ...r, name: names.get(r.name) ?? r.name.slice(0, 8) }))} /></Panel>}
    </>
  );
}

export function Agents() {
  const agents = useResource<Record<string, AgentInfo>>("/agents");
  const config = useResource<ConfigInfo>("/config");
  const stats = useResource<Stats>("/stats");
  return (
    <>
      <h1>Agents and providers</h1>
      <Problem message={agents.error ?? config.error} />
      <Panel title="Agents" action={<button type="button" onClick={agents.reload}>Check again</button>}>
        {!agents.data && <Empty>Checking agents...</Empty>}
        <ul className="agents">{Object.entries(agents.data ?? {}).map(([id, agent]) => {
          const measured = stats.data?.agents.find((a) => a.agent === id);
          const judged = (stats.data?.outcomes ?? []).filter((o) => o.agent === id && o.judged > 0);
          const usable = agent.probe?.available ?? false;
          return (
            <li key={id}>
              <p><strong>{id}</strong> <span className="meta">{[agent.probe?.version, agent.model].filter(Boolean).join(", ")}</span>
                <Badge tone={!agent.enabled ? "quiet" : usable ? "good" : "bad"}>{!agent.enabled ? "Disabled" : usable ? "Ready" : "Unavailable"}</Badge></p>
              <p>{agent.probe?.detail}</p>
              <p className="meta">{agent.adapter}, {agent.cost_tier} cost, strength {agent.strength} of 5
                {measured && `, ${Math.round(measured.success_rate * 100)}% of ${measured.steps} steps finished, ${duration(measured.average_duration_ms)} on average`}</p>
              {judged.length > 0 && <p className="meta">Held up when checked: {judged.map((o) => `${o.good} of ${o.judged} (${o.role}, ${o.kind})`).join("; ")}</p>}
              <p className="capabilities">{agent.capabilities.map((c) => <span key={c}>{c.replaceAll("_", " ")}</span>)}</p>
            </li>
          );
        })}</ul>
      </Panel>
      <Panel title="Model providers">
        {config.data && Object.keys(config.data.providers).length === 0 && <Empty>None configured. Add one under <a href="#/settings">Settings</a>.</Empty>}
        <ul className="agents">{Object.entries(config.data?.providers ?? {}).map(([id, p]) => (
          <li key={id}>
            <p><strong>{id}</strong> <span className="meta">{p.base_url}</span>
              <Badge tone={p.api_key_set === false ? "bad" : "good"}>{p.api_key_env === null ? "No key needed" : p.api_key_set ? "Key is set" : `${p.api_key_env} is not set`}</Badge></p>
            <p className="capabilities">{p.streaming && <span>streaming</span>}{p.tools && <span>tool calls</span>}</p>
          </li>
        ))}</ul>
      </Panel>
    </>
  );
}

export function Settings() {
  const config = useResource<ConfigInfo>("/config");
  const [text, setText] = useState<string>();
  const [saved, setSaved] = useState(false);
  useEffect(() => setText((old) => old ?? config.data?.text), [config.data]);
  if (!config.data || text === undefined) return <Problem message={config.error} />;
  return (
    <>
      <h1>Settings</h1>
      {config.data.untrusted && <p className="problem">{config.data.untrusted} is ignored. Review it, then run <code>router config trust</code>.</p>}
      <Panel title="Global configuration">
        <p>Saved to <code>{config.data.file}</code>. Refer to API keys by the name of their environment variable; do not paste them here.
          For example, <code>[agents.codex]</code> followed by <code>enabled = true</code> enables Codex.</p>
        <textarea className="editor" aria-label="Configuration" spellCheck={false} rows={24} value={text} onChange={(e) => { setText(e.target.value); setSaved(false); }} />
        <div className="actions">
          <Action kind="primary" run={async () => { await api("/config", "PUT", { text }); setSaved(true); config.reload(); }}>Save</Action>
          {saved && <span role="status">Saved. New runs use it.</span>}
        </div>
      </Panel>
    </>
  );
}

export function Health() {
  const checks = useResource<Check[]>("/doctor");
  const areas = [...new Set(checks.data?.map((c) => c.area))];
  return (
    <>
      <h1>System health</h1>
      <Problem message={checks.error} />
      <button type="button" onClick={checks.reload}>Check again</button>
      {!checks.data && <Empty>Checking...</Empty>}
      {areas.map((area) => (
        <Panel key={area} title={area.replace(/^./, (c) => c.toUpperCase())}>
          <ul className="agents">{checks.data?.filter((c) => c.area === area).map((c) => (
            <li key={c.name}>
              <p><strong>{c.name}</strong> <Badge tone={c.status === "ok" ? "good" : c.status === "warning" ? "wait" : "bad"}>{c.status}</Badge></p>
              <p>{c.detail}</p>
              {c.fix && <p className="hint">{c.fix}</p>}
            </li>
          ))}</ul>
        </Panel>
      ))}
    </>
  );
}
