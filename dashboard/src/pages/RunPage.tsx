import { useMemo, useState, type ReactNode } from "react";
import { api, useEvents, useResource } from "../api";
import { cost, dollars, duration, isActive, isFinished, isStopped, parseDiff, phases, stageLabel, status, statusTone, timeline, type DiffFile, type Entry } from "../logic";
import type { Assessment, Choice, Diff, Plan, Review, RunDetail, RunEvent, Step, TestResult, Verification } from "../types";
import { Action, Badge, Empty, Panel, Problem, RunStatus } from "../ui";

function assessed(a: Assessment): string {
  const e = a.estimate;
  return `${a.kind} task, ${a.complexity} complexity, ${a.risk} risk${a.confidence ? `, ${a.confidence} confidence` : ""}`
    + (e ? `. ${e.runs} similar runs took ${e.sessions.toFixed(1)} sessions and ${Math.round(e.agent_minutes)} min on average${e.usd === null ? "" : `, ${dollars(e.usd)}`}` : "");
}

function describe(event: RunEvent): { text: ReactNode; tone?: "good" | "bad" | "wait"; detail?: string[] } {
  switch (event.type) {
    case "state_changed":
      return { text: <strong>{status({ state: event.to, interrupted: false }).label}{event.reason ? `: ${event.reason}` : ""}</strong> };
    case "classified":
      return { text: assessed(event.assessment), detail: event.assessment.reasons };
    case "routed":
      return {
        text: <>{event.role} given to <strong>{event.agent}</strong>{event.model && ` (${event.model})`}</>,
        detail: [...event.reasons, ...event.rejected.map((r) => `Not chosen: ${r}`)],
      };
    case "agent_tool": return { text: <><code>{event.name}</code> <span className="mono">{event.detail}</span></> };
    case "permission": return { tone: "wait", text: `Denied: ${event.action} (${event.reason})` };
    case "agent_finished":
      return {
        tone: event.ok ? "good" : "bad",
        text: `${event.agent} ${event.ok ? "finished" : "failed"} after ${duration(event.duration_ms)}, ${cost(event.cost)}${event.error ? `: ${event.error}` : ""}`,
      };
    case "test_started": return { text: <>Running <code>{event.command}</code> {stageLabel[event.stage]}</> };
    case "verified": {
      const tone = statusTone(event.status);
      return { tone: tone === "good" || tone === "bad" ? tone : "wait", text: `Checks: ${event.status.replaceAll("_", " ")} - ${event.summary}`, detail: event.concerns };
    }
    case "test_finished":
      return {
        tone: event.passed ? "good" : "bad",
        text: <><code>{event.command}</code> {event.passed ? "passed" : event.timed_out ? "timed out" : `failed with exit code ${event.exit_code ?? "none"}`} in {duration(event.duration_ms)}</>,
      };
    case "reviewed":
      return { tone: event.verdict === "approve" ? "good" : "wait", text: `Review: ${event.verdict.replace("_", " ")}, ${event.findings} finding(s)${event.independent ? "" : ", not independent"}` };
    case "decision": return { text: `You ${event.approved ? "approved" : "did not approve"} the ${event.gate} step${event.comment ? `: ${event.comment}` : ""}` };
    case "warning": return { tone: "wait", text: event.message };
    case "note": return { text: event.message };
    default: return { text: event.type };
  }
}

function Line({ entry }: { entry: Entry }) {
  const time = <time dateTime={entry.at}>{new Date(entry.at).toLocaleTimeString()}</time>;
  if (entry.kind === "text") return <li className="said">{time}<pre>{entry.text.trim()}</pre></li>;
  if (entry.kind === "thought") return <li>{time}<details><summary>Reasoning</summary><pre>{entry.text.trim()}</pre></details></li>;
  const { text, tone, detail } = describe(entry.event);
  return (
    <li className={tone}>
      {time}
      {detail?.length ? <details><summary>{text}</summary><ul>{detail.map((d) => <li key={d}>{d}</li>)}</ul></details> : <span>{text}</span>}
    </li>
  );
}

function PlanView({ plan }: { plan: Plan }) {
  const list = (title: string, items: string[]) =>
    items.length > 0 && <><h3>{title}</h3><ol>{items.map((item, i) => <li key={i}>{item}</li>)}</ol></>;
  return <div className="prose"><p>{plan.summary}</p>{list("Steps", plan.steps)}{list("Acceptance criteria", plan.acceptance_criteria)}{list("Risks", plan.risks)}</div>;
}

function ReviewView({ review }: { review: Review }) {
  const tone = review.verdict === "approve" ? "good" : review.verdict === "inconclusive" ? "wait" : "bad";
  return (
    <div className="prose">
      <p>
        <Badge tone={tone}>{review.verdict.replace("_", " ")}</Badge>{" "}
        {review.reviewer && `by ${review.reviewer}`}{review.reviewer && !review.independent && " - this agent also worked on the change"}
      </p>
      <p>{review.summary}</p>
      {review.findings.length > 0 && (
        <><h3>Findings</h3><ul className="findings">{review.findings.map((f, i) => (
          <li key={i}><Badge tone={f.severity === "blocking" ? "bad" : f.severity === "major" ? "wait" : "quiet"}>{f.severity}</Badge>
            <span>{f.file && <code>{f.file}{f.line ? `:${f.line}` : ""}</code>} {f.message}</span></li>
        ))}</ul></>
      )}
      {review.criteria.length > 0 && (
        <><h3>Acceptance criteria</h3><ul className="findings">{review.criteria.map((c, i) => (
          <li key={i}><Badge tone={c.met ? "good" : "bad"}>{c.met ? "met" : "unmet"}</Badge><span>{c.criterion}{c.evidence && <small>{c.evidence}</small>}</span></li>
        ))}</ul></>
      )}
    </div>
  );
}

function VerificationView({ value }: { value: Verification }) {
  const names = (title: string, items: string[]) =>
    items.length > 0 && <><h3>{title}</h3><ul>{items.map((name) => <li key={name}><code>{name}</code></li>)}</ul></>;
  return (
    <div className="prose">
      <p><Badge tone={statusTone(value.status)}>{value.status.replaceAll("_", " ")}</Badge> {value.summary}</p>
      {value.concerns.length > 0 && <ul className="findings">{value.concerns.map((c, i) => (
        <li key={i}><Badge tone={c.blocking ? "wait" : "quiet"}>{c.kind.replaceAll("_", " ")}</Badge><span>{c.path && <code>{c.path}</code>} {c.message}</span></li>
      ))}</ul>}
      {names("New failures", value.new_failures)}
      {names("Failed before the change and still failing", value.remaining_failures)}
      {names("Fixed", value.fixed)}
      {names("Unreliable", value.flaky)}
    </div>
  );
}

function Tests({ tests }: { tests: TestResult[] }) {
  return (
    <ul className="tests">{tests.map((t, i) => (
      <li key={i}>
        <details open={!t.passed && i === tests.length - 1}>
          <summary><Badge tone={t.passed ? "good" : "bad"}>{t.passed ? "passed" : t.timed_out ? "timed out" : `exit ${t.exit_code ?? "none"}`}</Badge> <code>{t.command}</code> <span className="meta">{stageLabel[t.stage]}{t.attempt > 0 && `, pass ${t.attempt}`}, {duration(t.duration_ms)}</span></summary>
          <pre>{[t.stdout, t.stderr].map((s) => s.trim()).filter(Boolean).join("\n\n") || "No output."}</pre>
        </details>
      </li>
    ))}</ul>
  );
}

function FileDiff({ file }: { file: DiffFile }) {
  const long = file.lines.length > 600;
  return (
    <details className="file" open={!long}>
      <summary><code>{file.path}</code><span className="added">+{file.added}</span><span className="removed">-{file.removed}</span></summary>
      <div className="scroll"><table className="diff"><tbody>{file.lines.map((line, i) => (
        <tr key={i} className={line.kind}>
          <td>{line.old}</td><td>{line.new}</td>
          <td><span className="sign">{line.kind === "add" ? "+" : line.kind === "remove" ? "-" : " "}</span>{line.text}</td>
        </tr>
      ))}</tbody></table></div>
    </details>
  );
}

function Steps({ steps }: { steps: Step[] }) {
  return (
    <div className="scroll"><table>
      <thead><tr><th>Role</th><th>Agent</th><th>Result</th><th>Time</th><th>Tokens in / out</th><th>Tools</th><th>Cost</th></tr></thead>
      <tbody>{steps.map((s) => (
        <tr key={s.id}>
          <th scope="row">{s.role}</th><td>{s.agent}{(s.model || s.agent_version) && <small>{[s.model, s.agent_version].filter(Boolean).join(", ")}</small>}</td><td title={s.error ?? s.good_reason ?? undefined}>{s.status.replace("_", " ")}{s.good !== null && <small>{s.good ? "held up" : "did not hold up"}</small>}</td>
          <td>{duration(s.duration_ms)}</td><td>{s.usage.input_tokens?.toLocaleString() ?? "-"} / {s.usage.output_tokens?.toLocaleString() ?? "-"}</td>
          <td>{s.tool_calls}</td><td>{cost(s.cost)}</td>
        </tr>
      ))}</tbody>
    </table></div>
  );
}

function Decision({ detail, reload }: { detail: RunDetail; reload: () => void }) {
  const { run } = detail;
  const [comment, setComment] = useState("");
  const [accepted, setAccepted] = useState(false);
  const [limit, setLimit] = useState("");
  const post = (path: string, body?: Choice | { max_cost_usd: number }) => async () => {
    await api(`/runs/${run.id}/${path}`, "POST", body);
    setComment("");
    reload();
  };
  const planning = run.state === "awaiting_plan_approval";
  if (planning || run.state === "awaiting_final_approval") {
    const doubtful = !planning && detail.concerns !== null;
    const sessions = detail.steps.length;
    const risk = run.change_risk;
    return (
      <Panel title={planning ? "Approve this plan?" : "Integrate this change?"}>
        {!planning && (
          <p>{run.verified === true ? "All checks passed." : run.verification ? `Checks: ${run.verification.summary}.` : "Unverified: no checks were run."}{" "}
            Approving merges <code>{run.workspace?.branch}</code> into <code>{run.workspace?.target_branch ?? "a detached HEAD"}</code>.</p>
        )}
        {!planning && (
          <p className="meta">{sessions} agent session{sessions === 1 ? "" : "s"}{run.review ? "" : ", not reviewed by another agent"}
            {risk && `. Risk of the change: ${risk.level}${risk.signals.length ? ` (${risk.signals.join("; ")})` : ""}`}</p>
        )}
        {Object.entries(run.skipped ?? {}).map(([role, why]) => <p key={role}><Badge tone="wait">No {role}</Badge> {why}</p>)}
        <label>Instructions, if you want changes<textarea rows={2} value={comment} onChange={(e) => setComment(e.target.value)} /></label>
        {doubtful && <pre className="concerns">{detail.concerns}</pre>}
        {doubtful && (
          <label className="check"><input type="checkbox" checked={accepted} onChange={(e) => setAccepted(e.target.checked)} />{" "}
            I have looked at this and accept it</label>
        )}
        <div className="actions">
          <Action kind="primary" disabled={doubtful && !accepted} run={post("decision", { choice: "approve", ...(doubtful ? { accept_concerns: true } : {}) })}>{planning ? "Approve plan" : "Approve and integrate"}</Action>
          {!planning && <Action disabled={doubtful && !accepted} run={post("decision", { choice: "approve", pull_request: true, ...(doubtful ? { accept_concerns: true } : {}) })}>Open pull request</Action>}
          <Action run={post("decision", { choice: "request_changes", comment })} disabled={!comment.trim()}>Request changes</Action>
          <Action kind="danger" run={post("decision", { choice: "reject", ...(comment ? { comment } : {}) })}>Reject</Action>
        </div>
      </Panel>
    );
  }
  if (run.state === "awaiting_handoff") {
    return (
      <Panel title="Your turn">
        <p>Carry out the brief <code>{run.handoff_file}</code> in <code>{run.workspace?.worktree}</code>.</p>
        <div className="actions"><Action kind="primary" run={post("resume")}>The work is done</Action></div>
      </Panel>
    );
  }
  if (isStopped(run.state) || run.interrupted) {
    return (
      <Panel title="This run has stopped">
        <p>Its workspace is preserved{run.workspace && <> in <code>{run.workspace.worktree}</code></>}.</p>
        <label>New cost limit for the whole run (USD), if it reached the old one
          <input type="number" min="0.01" step="0.01" value={limit} onChange={(e) => setLimit(e.target.value)} placeholder="Unchanged" /></label>
        <div className="actions">
          <Action kind="primary" run={post("resume", limit ? { max_cost_usd: Number(limit) } : undefined)}>Resume</Action>
          {!run.interrupted && <Action kind="danger" run={post("decision", { choice: "reject" })}>Reject</Action>}
        </div>
      </Panel>
    );
  }
  return isActive(run.state) ? <div className="actions"><Action run={post("cancel")}>Stop run</Action></div> : null;
}

export function RunPage({ id }: { id: string }) {
  const detail = useResource<RunDetail>(`/runs/${id}`);
  const [events, setEvents] = useState<RunEvent[]>([]);
  const connected = useEvents(id, (batch) => {
    setEvents((old) => [...old, ...batch]);
    if (batch.some((e) => ["state_changed", "agent_finished", "test_finished", "verified", "reviewed"].includes(e.type))) detail.reload();
  });
  const run = detail.data?.run;
  // The diff only changes when the run moves on.
  const [diffFor, showDiff] = [run?.workspace && run.state !== "discovering" ? `${run.state}${run.updated_at}` : null, run && !run.answer];
  const diff = useResource<Diff>(diffFor && showDiff ? `/runs/${id}/diff?v=${encodeURIComponent(diffFor)}` : null);
  const files = useMemo(() => parseDiff(diff.data?.diff ?? ""), [diff.data]);
  const entries = useMemo(() => timeline(events), [events]);
  const visited = useMemo(() => phases(events), [events]);
  if (!detail.data || !run) return detail.error ? <Problem message={detail.error} /> : <Empty>Loading...</Empty>;
  return (
    <>
      <header className="run-title">
        <h1>{run.request.task}</h1>
        <p><RunStatus run={run} /> <span className="meta">{run.request.profile} profile, {run.request.repo}</span></p>
      </header>
      {run.error && <Problem message={run.error} />}
      {run.pull_request?.startsWith("https://") && <p><a href={run.pull_request} target="_blank" rel="noreferrer">{run.pull_request}</a></p>}
      <ol className="phases">{visited.map(({ state, visits }) => (
        <li key={state} aria-current={state === run.state ? "step" : undefined}>{status({ state, interrupted: false }).label}{visits > 1 && ` x${visits}`}</li>
      ))}</ol>
      <Decision detail={detail.data} reload={detail.reload} />
      {run.answer && <Panel title="Answer"><pre className="answer">{run.answer}</pre></Panel>}
      {run.review && <Panel title="Review"><ReviewView review={run.review} /></Panel>}
      {diff.error && <Problem message={`The changes cannot be shown: ${diff.error}`} />}
      {files.length > 0 && <Panel title={`Changes in ${files.length} file${files.length === 1 ? "" : "s"}`}>{files.map((f) => <FileDiff key={f.path} file={f} />)}</Panel>}
      {detail.data.tests.length > 0 && (
        <Panel title="Checks">
          {run.verification && <VerificationView value={run.verification} />}
          {run.combined && <><h3>Together with newer commits of the target branch</h3><VerificationView value={run.combined.verification} /></>}
          <Tests tests={detail.data.tests} />
        </Panel>
      )}
      {run.plan && <Panel title="Plan"><PlanView plan={run.plan} /></Panel>}
      {detail.data.steps.length > 0 && <Panel title="Agents"><Steps steps={detail.data.steps} /></Panel>}
      <Panel title="Activity" action={<span className="meta">{isFinished(run.state) ? "Finished" : connected ? "Live" : "Reconnecting..."}</span>}>
        <ol className="activity">{entries.map((entry) => <Line key={entry.id} entry={entry} />)}</ol>
      </Panel>
    </>
  );
}
