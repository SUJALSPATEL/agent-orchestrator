//! Token usage and honest cost accounting.

use serde::{Deserialize, Serialize};
use std::ops::AddAssign;

/// Token counts as reported by an agent or provider. `None` means the source
/// did not report the number, which is different from zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Portion of `input_tokens` served from a cache.
    pub cached_tokens: Option<u64>,
}

impl Usage {
    /// Takes off what is known from before, of a count that includes it. A
    /// number that is smaller than that cannot include it.
    pub fn since(&self, before: &Usage) -> Usage {
        let off = |all: Option<u64>, before: Option<u64>| {
            all.map(|n| n.checked_sub(before.unwrap_or(0)).unwrap_or(n))
        };
        Usage {
            input_tokens: off(self.input_tokens, before.input_tokens),
            output_tokens: off(self.output_tokens, before.output_tokens),
            cached_tokens: off(self.cached_tokens, before.cached_tokens),
        }
    }
}

impl AddAssign<&Usage> for Usage {
    fn add_assign(&mut self, other: &Usage) {
        for (mine, theirs) in [
            (&mut self.input_tokens, other.input_tokens),
            (&mut self.output_tokens, other.output_tokens),
            (&mut self.cached_tokens, other.cached_tokens),
        ] {
            if let Some(n) = theirs {
                *mine = Some(mine.unwrap_or(0) + n);
            }
        }
    }
}

/// What a step cost, and how that number was obtained.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cost {
    /// A charge stated by the provider's API response.
    Reported { usd: f64 },
    /// Calculated from token counts, by the agent or from configured pricing.
    Estimated { usd: f64 },
    /// Covered by a subscription; no per-run price exists.
    Subscription,
    #[default]
    Unknown,
}

impl Cost {
    pub fn usd(self) -> Option<f64> {
        match self {
            Self::Reported { usd } | Self::Estimated { usd } => Some(usd),
            Self::Subscription | Self::Unknown => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Reported { .. } => "reported",
            Self::Estimated { .. } => "estimated",
            Self::Subscription => "subscription",
            Self::Unknown => "unknown",
        }
    }
}

/// User-supplied price list entry, in USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    /// Defaults to the full input price.
    pub cached_input_per_mtok: Option<f64>,
}

impl Pricing {
    /// Returns `None` unless both input and output counts are known.
    pub fn estimate(&self, usage: &Usage) -> Option<f64> {
        let (input, output) = (usage.input_tokens?, usage.output_tokens?);
        let cached = usage.cached_tokens.unwrap_or(0).min(input);
        let cached_price = self.cached_input_per_mtok.unwrap_or(self.input_per_mtok);
        Some(
            ((input - cached) as f64 * self.input_per_mtok
                + cached as f64 * cached_price
                + output as f64 * self.output_per_mtok)
                / 1e6,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_discount_cached_tokens_and_refuse_to_guess() {
        let p = Pricing {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.2),
        };
        let usage = Usage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(100_000),
            cached_tokens: Some(500_000),
        };
        assert!((p.estimate(&usage).unwrap() - 2.1).abs() < 1e-9);
        assert_eq!(
            p.estimate(&Usage {
                output_tokens: None,
                ..usage
            }),
            None
        );
    }

    #[test]
    fn a_continued_session_is_not_counted_twice() {
        let all = Usage {
            input_tokens: Some(50),
            output_tokens: Some(5),
            cached_tokens: None,
        };
        let before = Usage {
            input_tokens: Some(20),
            output_tokens: Some(9),
            cached_tokens: Some(1),
        };
        let own = all.since(&before);
        assert_eq!((own.input_tokens, own.output_tokens), (Some(30), Some(5)));
        assert_eq!(own.cached_tokens, None);
    }

    #[test]
    fn summing_keeps_unreported_counts_unreported() {
        let mut total = Usage::default();
        total += &Usage {
            input_tokens: Some(5),
            ..Default::default()
        };
        total += &Usage {
            input_tokens: Some(7),
            ..Default::default()
        };
        assert_eq!(
            total,
            Usage {
                input_tokens: Some(12),
                ..Default::default()
            }
        );
    }
}
