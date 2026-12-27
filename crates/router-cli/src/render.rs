//! Text output.

use router_core::{
    Cost, EventKind, RunState, Usage,
    handoff::Review,
    quota::Observation,
    verification::{Stage, Status as VerificationStatus, Verification},
};
use router_engine::{
    Pruned,
    doctor::{Check, Status},
};
use router_store::{CostRow, RunView, Stats};
use std::io::IsTerminal;

/// Removes control characters: agent output must not be able to drive the
/// terminal it is shown in.
pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

#[derive(Clone, Copy)]
pub enum Tone {
    Good,
    Bad,
    Warn,
    Dim,
    Strong,
}

pub fn paint(tone: Tone, text: &str) -> String {
    if !std::io::stdout().is_terminal() || std::env::var_os("NO_COLOR").is_some() {
        return text.to_string();
    }
    let code = match tone {
        Tone::Good => 32,
        Tone::Bad => 31,
        Tone::Warn => 33,
        Tone::Dim => 2,
        Tone::Strong => 1,
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}

pub fn state(state: RunState) -> String {
    let tone = match state {
        RunState::Completed => Tone::Good,
        RunState::Failed | RunState::NeedsAttention => Tone::Bad,
        s if s.is_waiting() => Tone::Warn,
        RunState::Cancelled | RunState::Rejected => Tone::Dim,
        _ => Tone::Strong,
    };
    paint(tone, &state.as_str().replace('_', " "))
}

pub fn duration(ms: u64) -> String {
    match ms / 1000 {
        0 => format!("{ms}ms"),
        s @ 1..60 => format!("{s}s"),
        s => format!("{}m{:02}s", s / 60, s % 60),
    }
}

pub fn cost(cost: Cost) -> String {
    match cost {
        Cost::Reported { usd } => format!("${usd:.4}"),
        Cost::Estimated { usd } => format!("~${usd:.4} (estimate)"),
        Cost::Subscription => "subscription".into(),
        Cost::Unknown => "cost unknown".into(),
    }
}

pub fn usage(usage: &Usage) -> String {
    match (usage.input_tokens, usage.output_tokens) {
        (None, None) => String::new(),
        (input, output) => {
            let show = |n: Option<u64>| n.map_or("?".into(), |n| n.to_string());
            format!(", {} in / {} out tokens", show(input), show(output))
        }
    }
}

/// One line per event, or `None` for events not worth a line by themselves.
pub fn event(kind: &EventKind) -> Option<String> {
    Some(match kind {
        EventKind::StateChanged { to, reason, .. } => {
            let why = reason
                .as_ref()
                .map(|r| format!(" - {}", clean(r)))
                .unwrap_or_default();
            format!("{} {}{why}", paint(Tone::Strong, "==>"), state(*to))
        }
        EventKind::Classified { assessment: a } => {
            let mut out = format!(
                "    {} task, {} complexity, {} risk ({} confidence)  {}",
                a.kind,
                a.complexity,
                a.risk,
                a.confidence,
                paint(Tone::Dim, &clean(&a.reasons.join("; ")))
            );
            if let Some(e) = &a.estimate {
                let cost = e
                    .usd
                    .map_or("cost not known".into(), |usd| format!("${usd:.2}"));
                out.push_str(&format!(
                    "\n    {} similar runs took {:.1} sessions, {:.0} minutes, {cost} on average",
                    e.runs, e.sessions, e.agent_minutes
                ));
            }
            out
        }
        EventKind::Routed {
            role,
            agent,
            model,
            reasons,
            ..
        } => {
            let model = model
                .as_ref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            let why = paint(Tone::Dim, &clean(&reasons.join("; ")));
            format!("    {role}: {}{model}  {why}", paint(Tone::Strong, agent))
        }
        EventKind::AgentTool { name, detail, .. } => {
            let detail = clean(detail).replace('\n', " ");
            paint(
                Tone::Dim,
                &format!(
                    "    [{}] {}",
                    clean(name),
                    detail.chars().take(120).collect::<String>()
                ),
            )
        }
        EventKind::Permission {
            action,
            allowed: false,
            reason,
            ..
        } => paint(
            Tone::Warn,
            &format!("    denied: {} ({reason})", clean(action)),
        ),
        EventKind::AgentFinished {
            agent,
            ok,
            duration_ms,
            usage: u,
            cost: c,
            error,
            ..
        } => {
            let (tone, word) = if *ok {
                (Tone::Good, "finished")
            } else {
                (Tone::Bad, "failed")
            };
            let error = error
                .as_ref()
                .map(|e| format!(": {}", clean(e)))
                .unwrap_or_default();
            let summary = format!("    {agent} {word} in {}{error}", duration(*duration_ms));
            format!(
                "{} {}",
                paint(tone, &summary),
                paint(Tone::Dim, &format!("({}{})", cost(*c), usage(u)))
            )
        }
        EventKind::TestStarted { stage, command } => {
            format!("    running `{}`{}", clean(command), on(*stage))
        }
        EventKind::Verified {
            status, summary, ..
        } => {
            let line = format!("{}: {}", status.as_str().replace('_', " "), clean(summary));
            format!("    {}", paint(status_tone(*status), &line))
        }
        EventKind::TestFinished {
            command,
            passed,
            exit_code,
            timed_out,
            duration_ms,
            ..
        } => {
            let outcome = match (passed, timed_out, exit_code) {
                (true, ..) => paint(Tone::Good, "passed"),
                (_, true, _) => paint(Tone::Bad, "timed out"),
                (.., Some(code)) => paint(Tone::Bad, &format!("failed with exit code {code}")),
                _ => paint(Tone::Bad, "was killed"),
            };
            format!(
                "    `{}` {outcome} in {}",
                clean(command),
                duration(*duration_ms)
            )
        }
        EventKind::Reviewed {
            verdict,
            findings,
            independent,
        } => format!(
            "    review: {} with {findings} finding(s){}",
            verdict.as_str().replace('_', " "),
            if *independent {
                ""
            } else {
                " - not independent"
            }
        ),
        EventKind::Decision {
            gate,
            approved,
            comment,
        } => {
            let comment = comment
                .as_ref()
                .map(|c| format!(": {}", clean(c)))
                .unwrap_or_default();
            format!(
                "    {gate} {}{comment}",
                if *approved {
                    "approved"
                } else {
                    "not approved"
                }
            )
        }
        EventKind::Note { message } => format!("    {}", clean(message)),
        EventKind::Warning { message } => {
            paint(Tone::Warn, &format!("    warning: {}", clean(message)))
        }
        EventKind::AgentStarted { .. }
        | EventKind::AgentText { .. }
        | EventKind::AgentThought { .. }
        | EventKind::Permission { .. } => return None,
    })
}

fn on(stage: Stage) -> &'static str {
    match stage {
        Stage::Baseline => " before any change",
        Stage::Change => "",
        Stage::Rerun => " once more",
        Stage::Original => " with the original tests",
        Stage::Combined => " together with newer commits",
        Stage::Target => " on the target branch alone",
    }
}

fn status_tone(status: VerificationStatus) -> Tone {
    match status.verdict() {
        Some(true) => Tone::Good,
        Some(false) => Tone::Bad,
        None => Tone::Warn,
    }
}

pub fn verification(v: &Verification) -> String {
    use VerificationStatus as S;
    let result = match v.status {
        S::Passed => "passed",
        S::Fixed => "passed, including some that failed before",
        S::PreExistingFailures => "fail as they did before the change",
        S::Failed => "failed",
        S::Regression => "failed, a regression",
        S::Flaky => "are unreliable",
        S::Inconclusive => "are inconclusive",
        S::Compromised => "are compromised",
        S::Unverified => "were not run",
    };
    let text = clean(&v.describe());
    let rest = text.split_once('\n').map_or("", |(_, rest)| rest);
    let first = format!("Checks {result}: {}.", clean(&v.summary));
    format!("{}\n{rest}", paint(status_tone(v.status), &first))
        .trim_end()
        .to_string()
}

pub fn run_line(view: &RunView) -> String {
    let run = &view.run;
    let task: String = clean(run.request.task.lines().next().unwrap_or_default())
        .chars()
        .take(60)
        .collect();
    let status = if view.interrupted {
        paint(Tone::Bad, "interrupted")
    } else {
        state(run.state)
    };
    format!(
        "{}  {}  {status}  {task}",
        run.short_id(),
        run.created_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
    )
}

pub fn review(review: &Review) -> String {
    let mut out = format!(
        "Review by {}{}: {}\n",
        if review.reviewer.is_empty() {
            "nobody"
        } else {
            &review.reviewer
        },
        if review.independent {
            ""
        } else {
            " (not independent)"
        },
        review.verdict.as_str().replace('_', " ")
    );
    if !review.summary.trim().is_empty() {
        out.push_str(&format!("{}\n", clean(review.summary.trim())));
    }
    for criterion in &review.criteria {
        let mark = if criterion.met {
            paint(Tone::Good, "met  ")
        } else {
            paint(Tone::Bad, "unmet")
        };
        out.push_str(&format!("  {mark} {}\n", clean(&criterion.criterion)));
    }
    for finding in &review.findings {
        out.push_str(&format!("  {}\n", clean(&finding.to_string())));
    }
    out
}

pub fn diff(text: &str) -> String {
    clean(text)
        .lines()
        .map(|line| match line.as_bytes().first() {
            Some(b'+') => paint(Tone::Good, line),
            Some(b'-') => paint(Tone::Bad, line),
            Some(b'@') => paint(Tone::Strong, line),
            _ => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn checks(checks: &[Check]) -> String {
    let mut out = String::new();
    let mut area = "";
    for check in checks {
        if check.area != area {
            area = check.area;
            out.push_str(&format!("{}\n", paint(Tone::Strong, area)));
        }
        let mark = match check.status {
            Status::Ok => paint(Tone::Good, "ok     "),
            Status::Warning => paint(Tone::Warn, "warning"),
            Status::Problem => paint(Tone::Bad, "problem"),
        };
        out.push_str(&format!(
            "  {mark}  {}: {}\n",
            check.name,
            clean(&check.detail)
        ));
        if let Some(fix) = &check.fix {
            out.push_str(&format!("           -> {}\n", clean(fix)));
        }
    }
    out
}

/// How an amount of time from now reads.
fn from_now(at: chrono::DateTime<chrono::Utc>) -> String {
    let minutes = (at - chrono::Utc::now()).num_minutes().max(0);
    match minutes {
        0..60 => format!("{minutes} min"),
        60..2880 => format!("{} h {} min", minutes / 60, minutes % 60),
        _ => format!("{} days", minutes / 1440),
    }
}

pub fn quota(known: &[Observation], details: &[(String, String)]) -> String {
    let now = chrono::Utc::now();
    let mut out = String::new();
    for o in known {
        let window = o.window.replace('_', " ");
        let used = match (o.limited, o.used_percent) {
            _ if !o.is_current(now) => paint(Tone::Dim, "was reset since; not known"),
            (true, _) => paint(Tone::Bad, "used up"),
            (false, Some(used)) => {
                let tone = if used >= 80.0 { Tone::Warn } else { Tone::Good };
                paint(tone, &format!("{used:.0}% used"))
            }
            (false, None) => "available; amount not stated".into(),
        };
        let reset = o
            .resets_at
            .filter(|at| *at > now)
            .map_or(String::new(), |at| format!(", resets in {}", from_now(at)));
        let age = (now - o.observed_at).num_minutes();
        out.push_str(&format!(
            "{:<8} {window:<16} {used}{reset}  {}\n",
            clean(&o.account),
            paint(Tone::Dim, &format!("({}, {age} min ago)", o.source))
        ));
    }
    for (account, detail) in details {
        if !known
            .iter()
            .any(|o| o.account == *account && o.is_current(now))
        {
            out.push_str(&format!("{account:<8} not known: {}\n", clean(detail)));
        }
    }
    if out.is_empty() {
        out.push_str("No enabled agent uses a subscription whose limits can be read.\n");
    }
    out.push_str("These concern the whole account, other programs included.");
    out
}

/// For Claude Code's status line.
pub fn quota_line(seen: &[Observation]) -> String {
    let parts = seen.iter().filter_map(|o| {
        let window = if o.window == "five_hour" { "5h" } else { "7d" };
        Some(format!("{window} {:.0}%", o.used_percent?))
    });
    parts.collect::<Vec<_>>().join(" | ")
}

pub fn stats(stats: &Stats) -> String {
    let percent =
        |rate: Option<f64>| rate.map_or("no data yet".into(), |r| format!("{:.0}%", r * 100.0));
    let mut out = format!(
        "{} runs, {} completed\nFirst check failed: {}\nReviews requesting changes: {}\nAccepted by you: {}\n",
        stats.runs,
        stats.completed_runs,
        percent(stats.first_attempt_failure_rate),
        percent(stats.review_defect_rate),
        percent(stats.acceptance_rate)
    );
    let table = |title: &str, rows: &[CostRow]| {
        let mut out = format!(
            "\n{}\n",
            paint(
                Tone::Strong,
                &format!("{title:<16} steps   charged  estimated  unpriced")
            )
        );
        for r in rows {
            let name: String = r.name.chars().take(16).collect();
            out.push_str(&format!(
                "{name:<16} {:>5}  {:>8.4}   {:>8.4}  {:>8}\n",
                r.steps, r.reported_usd, r.estimated_usd, r.unpriced_steps
            ));
        }
        out
    };
    let known = |n: Option<f64>, text: fn(f64) -> String| n.map_or("no data yet".into(), text);
    out.push_str(&format!(
        "Per completed run, failed ones included: {} known cost, {} sessions\n",
        known(stats.usd_per_completed_run, |n| format!("${n:.4}")),
        known(stats.sessions_per_completed_run, |n| format!("{n:.1}"))
    ));
    out.push_str(&table("By provider", &stats.by_provider));
    out.push_str(&table("By role", &stats.by_role));
    out.push_str(&format!(
        "\n{}\n",
        paint(
            Tone::Strong,
            "Agent            steps  finished  average time"
        )
    ));
    for a in &stats.agents {
        let time = a
            .average_duration_ms
            .map_or("-".into(), |ms| duration(ms as u64));
        out.push_str(&format!(
            "{:<16} {:>5}  {:>7.0}%  {time}\n",
            a.agent,
            a.steps,
            a.success_rate * 100.0
        ));
    }
    out.push_str(&format!(
        "\n{}\n",
        paint(
            Tone::Strong,
            "Work that held up  role          task          held up"
        )
    ));
    let outcomes = std::mem::take(&mut out);
    if !stats.context.is_empty() {
        out.push_str(&format!(
            "\n{}\n",
            paint(
                Tone::Strong,
                "Input tokens per step   ours (estimated)     in total       cached"
            )
        ));
    }
    for c in &stats.context {
        out.push_str(&format!(
            "{:<23} {:>16.0} {:>12.0} {:>12.0}\n",
            c.role, c.prompt_tokens, c.input_tokens, c.cached_tokens
        ));
    }
    out.push_str(&outcomes);
    for o in stats.outcomes.iter().filter(|o| o.judged > 0) {
        out.push_str(&format!(
            "{:<18} {:<13} {:<13} {} of {}\n",
            o.agent, o.role, o.kind, o.good, o.judged
        ));
    }
    out
}

pub fn pruned(pruned: &Pruned, dry_run: bool) -> String {
    let verb = if dry_run { "Would delete" } else { "Deleted" };
    let mut out = format!("{verb} {} run(s).", pruned.runs.len());
    if dry_run {
        for id in &pruned.runs {
            out.push_str(&format!("\n  {}", &id.simple().to_string()[..8]));
        }
    }
    if pruned.trimmed > 0 {
        out.push_str(&format!(
            "\nDeleted the output of {} more, keeping their results.",
            pruned.trimmed
        ));
    }
    for why in &pruned.kept_because {
        out.push_str(&format!("\nKept {}", clean(why)));
    }
    out + &format!(
        "\nThe history takes {:.1} MB.",
        pruned.bytes as f64 / (1024.0 * 1024.0)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_output_cannot_control_the_terminal() {
        assert_eq!(
            clean("a\x1b]0;evil\x07\x1b[2Jb\r\n\tc\u{9b}d"),
            "a]0;evil[2Jb\n\tcd"
        );
    }

    #[test]
    fn costs_say_what_they_are() {
        assert_eq!(cost(Cost::Estimated { usd: 0.5 }), "~$0.5000 (estimate)");
        assert_eq!(cost(Cost::Subscription), "subscription");
        assert_eq!(duration(61_500), "1m01s");
    }
}
