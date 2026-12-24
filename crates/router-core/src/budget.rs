//! Limits on what one run may consume.
//!
//! Money and subscriptions are different things: a subscription has no price
//! per run, but its allowance is limited too. Sessions and time can always be
//! counted; money and tokens only as far as agents report them.

use crate::config::{Limits, Profile};
use serde::{Deserialize, Serialize};

/// What a run has consumed so far, as far as it is known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Spent {
    pub reported_usd: f64,
    pub estimated_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Agent sessions started, including failed ones.
    pub sessions: u32,
    pub agent_ms: u64,
}

impl Spent {
    pub fn usd(&self) -> f64 {
        self.reported_usd + self.estimated_usd
    }
}

/// The strictest of the limits that apply. `None` means unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Budget {
    pub cost_usd: Option<f64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub sessions: Option<u32>,
    pub agent_minutes: Option<u64>,
    pub warn_at: f64,
}

impl Budget {
    pub fn new(limits: &Limits, profile: &Profile, requested_usd: Option<f64>) -> Self {
        let costs = [limits.max_cost_usd, profile.max_cost_usd, requested_usd];
        let sessions = [limits.max_sessions, profile.max_sessions];
        Self {
            cost_usd: costs.into_iter().flatten().reduce(f64::min),
            input_tokens: limits.max_input_tokens,
            output_tokens: limits.max_output_tokens,
            sessions: sessions.into_iter().flatten().min(),
            agent_minutes: limits.max_agent_minutes,
            warn_at: limits.warn_at,
        }
    }

    /// Share used of each limit that is set, with a description.
    fn shares(&self, spent: &Spent) -> Vec<(f64, String)> {
        let mut out = Vec::new();
        let mut add = |used: f64, limit: Option<f64>, text: String| {
            if let Some(limit) = limit {
                // A limit of zero is reached before anything is spent.
                let share = if limit > 0.0 { used / limit } else { 1.0 };
                out.push((share, text));
            }
        };
        let usd = self.cost_usd.unwrap_or_default();
        add(
            spent.usd(),
            self.cost_usd,
            format!(
                "cost limit (${:.2} of ${usd:.2}: ${:.2} charged, ${:.2} estimated)",
                spent.usd(),
                spent.reported_usd,
                spent.estimated_usd
            ),
        );
        for (name, used, limit) in [
            ("input token", spent.input_tokens, self.input_tokens),
            ("output token", spent.output_tokens, self.output_tokens),
            (
                "session",
                spent.sessions.into(),
                self.sessions.map(u64::from),
            ),
            ("agent time", spent.agent_ms / 60_000, self.agent_minutes),
        ] {
            let unit = if name == "agent time" { " minutes" } else { "" };
            add(
                used as f64,
                limit.map(|l| l as f64),
                format!(
                    "{name} limit ({used} of {}{unit})",
                    limit.unwrap_or_default()
                ),
            );
        }
        out
    }

    /// Describes a limit that leaves nothing for another agent.
    pub fn exhausted(&self, spent: &Spent) -> Option<String> {
        let mut shares = self.shares(spent).into_iter();
        shares
            .find(|(share, _)| *share >= 1.0)
            .map(|(_, text)| text)
    }

    /// Limits that are nearly used up.
    pub fn nearly(&self, spent: &Spent) -> Vec<String> {
        let near = |share: f64| (self.warn_at..1.0).contains(&share);
        self.shares(spent)
            .into_iter()
            .filter(|(share, _)| near(*share))
            .map(|(_, text)| text)
            .collect()
    }

    pub fn usd_left(&self, spent: &Spent) -> Option<f64> {
        self.cost_usd.map(|limit| (limit - spent.usd()).max(0.0))
    }

    pub fn seconds_left(&self, spent: &Spent) -> Option<u64> {
        let limit = self.agent_minutes?;
        Some((limit * 60).saturating_sub(spent.agent_ms / 1000).max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strictest_limit_counts_and_charges_stay_apart_from_estimates() {
        let limits = Limits {
            max_cost_usd: Some(5.0),
            max_sessions: Some(10),
            max_agent_minutes: Some(30),
            warn_at: 0.8,
            ..Default::default()
        };
        let profile = Profile {
            max_sessions: Some(4),
            ..Default::default()
        };
        let budget = Budget::new(&limits, &profile, Some(2.0));
        let mut spent = Spent {
            reported_usd: 1.0,
            estimated_usd: 0.7,
            sessions: 2,
            agent_ms: 29 * 60_000,
            ..Default::default()
        };
        assert_eq!(budget.exhausted(&spent), None);
        let nearly = budget.nearly(&spent);
        assert_eq!(nearly.len(), 2, "{nearly:?}");
        assert!(nearly[0].contains("$1.00 charged, $0.70 estimated"));
        assert_eq!(budget.seconds_left(&spent), Some(60));
        spent.sessions = 4;
        assert_eq!(
            budget.exhausted(&spent).unwrap(),
            "session limit (4 of 4)",
            "a subscription is limited without a price"
        );
    }

    #[test]
    fn without_limits_nothing_is_exhausted() {
        let budget = Budget::new(&Limits::default(), &Profile::default(), None);
        let spent = Spent {
            reported_usd: 1e6,
            input_tokens: u64::MAX,
            sessions: u32::MAX,
            ..Default::default()
        };
        assert_eq!(
            (budget.exhausted(&spent), budget.usd_left(&spent)),
            (None, None)
        );
    }
}
