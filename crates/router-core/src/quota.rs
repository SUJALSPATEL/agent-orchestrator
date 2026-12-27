//! How much of a subscription's allowance is used up, in the provider's own
//! units. Observations concern the whole account, which other programs use as
//! well, so they are never attributed to one session.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    /// Whose allowance: `claude` or `codex`.
    pub account: String,
    /// Such as `five_hour` or `seven_day`.
    pub window: String,
    pub used_percent: Option<f64>,
    /// Requests are refused until the window resets.
    pub limited: bool,
    pub resets_at: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
    /// Interface that it was learnt from.
    pub source: String,
}

impl Observation {
    /// Whether it still says something. Use only grows until a window resets,
    /// so until then an old number is at least a lower bound.
    pub fn is_current(&self, now: DateTime<Utc>) -> bool {
        match self.resets_at {
            Some(at) => at > now,
            None => now - self.observed_at < TimeDelta::minutes(15),
        }
    }

    /// Some windows only count the use of one model family.
    fn concerns(&self, model: Option<&str>) -> bool {
        match self.window.as_str() {
            "overage" => false,
            window => match window.strip_prefix("seven_day_") {
                Some(family @ ("opus" | "sonnet")) => model.is_some_and(|m| m.contains(family)),
                _ => true,
            },
        }
    }
}

/// The tightest window of an account.
#[derive(Debug, Clone, PartialEq)]
pub struct Pressure {
    pub used_percent: f64,
    pub window: String,
    pub limited: bool,
    pub resets_at: Option<DateTime<Utc>>,
}

/// `None` if nothing current is known, which is not the same as plenty left.
pub fn pressure(
    observations: &[Observation],
    account: &str,
    model: Option<&str>,
    now: DateTime<Utc>,
) -> Option<Pressure> {
    observations
        .iter()
        .filter(|o| o.account == account && o.is_current(now) && o.concerns(model))
        .filter(|o| o.limited || o.used_percent.is_some())
        .map(|o| Pressure {
            used_percent: o.used_percent.unwrap_or(100.0).clamp(0.0, 100.0),
            window: o.window.clone(),
            limited: o.limited,
            resets_at: o.resets_at,
        })
        .max_by(|a, b| {
            let rank = |p: &Pressure| (p.limited, p.used_percent);
            rank(a)
                .partial_cmp(&rank(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(window: &str, used: f64, resets_in: i64, age: i64) -> Observation {
        let now = Utc::now();
        Observation {
            account: "claude".into(),
            window: window.into(),
            used_percent: Some(used),
            limited: false,
            resets_at: (resets_in != 0).then(|| now + TimeDelta::minutes(resets_in)),
            observed_at: now - TimeDelta::minutes(age),
            source: "test".into(),
        }
    }

    #[test]
    fn the_tightest_current_window_counts() {
        let now = Utc::now();
        let all = [
            seen("five_hour", 97.0, -1, 200),
            seen("seven_day", 60.0, 5000, 3000),
            seen("seven_day_opus", 90.0, 5000, 10),
            seen("five_hour", 10.0, 0, 60),
        ];
        let used = |model| pressure(&all, "claude", model, now).unwrap().used_percent;
        assert_eq!(used(None), 60.0, "a window that was reset says nothing");
        assert_eq!(used(Some("claude-opus-5")), 90.0);
        assert_eq!(pressure(&all, "codex", None, now), None);

        let mut refused = seen("five_hour", 50.0, 30, 1);
        refused.limited = true;
        let all = [refused, seen("seven_day", 80.0, 5000, 1)];
        assert!(pressure(&all, "claude", None, now).unwrap().limited);
    }
}
