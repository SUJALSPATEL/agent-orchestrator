//! Deterministic agent selection.
//!
//! Hard constraints (enabled, role, capabilities, availability, avoidance)
//! eliminate agents; the rest are ranked by an explainable score.

use crate::quota::Pressure;
use crate::{
    config::{Config, Profile},
    domain::{Assessment, Capabilities, Capability, CostTier, Level, Role, TaskKind},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

/// Measurements only influence routing once there are enough of them.
pub const MIN_SAMPLES: u32 = 5;

/// Share of a limit from which on an agent is spared if another will do.
const SPARE_FROM: f64 = 70.0;

/// What is currently known about a configured agent.
#[derive(Debug, Clone, Default)]
pub struct Candidate {
    pub capabilities: Capabilities,
    /// Why the agent cannot be used right now; `None` when it is available.
    pub unavailable: Option<String>,
    pub history: History,
    /// How much of its subscription is used up, if that is known.
    pub quota: Option<Pressure>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    /// Pieces of work of which it is known whether they held up.
    pub samples: u32,
    pub successes: u32,
    /// What they have in common with the task, such as `bugfix`.
    pub basis: String,
}

/// One piece of work and what became of it.
#[derive(Debug, Clone)]
pub struct Sample {
    pub good: bool,
    pub kind: Option<TaskKind>,
    pub complexity: Option<Level>,
    pub same_repository: bool,
}

impl History {
    /// From the most similar work of which there is enough.
    pub fn similar(samples: &[Sample], kind: TaskKind, complexity: Level) -> Self {
        type Filter<'a> = (String, Box<dyn Fn(&Sample) -> bool + 'a>);
        let same_kind = move |s: &Sample| s.kind == Some(kind);
        let filters: [Filter<'_>; 4] = [
            (
                format!("{kind} in this repository"),
                Box::new(move |s| same_kind(s) && s.same_repository),
            ),
            (
                format!("{complexity} complexity {kind}"),
                Box::new(move |s| same_kind(s) && s.complexity == Some(complexity)),
            ),
            (kind.to_string(), Box::new(same_kind)),
            ("task".into(), Box::new(|_| true)),
        ];
        let mut found = Self::default();
        for (basis, filter) in filters {
            let chosen: Vec<_> = samples.iter().filter(|s| filter(s)).collect();
            found = Self {
                samples: chosen.len() as u32,
                successes: chosen.iter().filter(|s| s.good).count() as u32,
                basis,
            };
            if found.samples >= MIN_SAMPLES {
                break;
            }
        }
        found
    }

    /// Success rates that these results are compatible with (80% Wilson
    /// interval). Wide as long as there are few.
    fn range(&self) -> (f64, f64) {
        if self.samples == 0 {
            return (0.0, 1.0);
        }
        const Z: f64 = 1.2816;
        let n = f64::from(self.samples);
        let rate = f64::from(self.successes) / n;
        let middle = rate + Z * Z / (2.0 * n);
        let spread = Z * (rate * (1.0 - rate) / n + Z * Z / (4.0 * n * n)).sqrt();
        let scale = 1.0 + Z * Z / n;
        ((middle - spread) / scale, (middle + spread) / scale)
    }

    fn is_reliable(&self) -> bool {
        self.samples >= MIN_SAMPLES && self.range().0 >= 0.6
    }

    fn is_unreliable(&self) -> bool {
        self.samples >= MIN_SAMPLES && self.range().1 < 0.5
    }

    /// Points for the score. Two imaginary successes and failures keep a short
    /// lucky or unlucky series from counting as much as a long record.
    fn points(&self) -> Option<f64> {
        let (good, all) = (f64::from(self.successes), f64::from(self.samples));
        let points = ((good + 2.0) / (all + 4.0) - 0.5) * 10.0;
        (self.samples >= MIN_SAMPLES).then_some(points)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub agent: String,
    pub reasons: Vec<String>,
    /// Why each other agent was not chosen.
    pub rejected: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RoutingError {
    #[error("agent '{0}' is not defined in the configuration")]
    Unknown(String),
    #[error("agent '{agent}' cannot act as {role}: {reason}")]
    Unsuitable {
        agent: String,
        role: Role,
        reason: String,
    },
    #[error("no agents are enabled; run `router init` or enable one under [agents]")]
    NoneEnabled,
    #[error("no enabled agent can act as {role}:\n  - {}", .rejected.join("\n  - "))]
    NoneSuitable { role: Role, rejected: Vec<String> },
}

pub struct Query<'a> {
    pub config: &'a Config,
    pub profile: &'a Profile,
    pub role: Role,
    pub assessment: &'a Assessment,
    pub candidates: &'a BTreeMap<String, Candidate>,
    /// Chosen by the user. Bypasses preference, never constraints.
    pub explicit: Option<&'a str>,
    /// Restricts the choice to the profile's escalation agents.
    pub escalating: bool,
    /// Agents that have already failed this step.
    pub exclude: &'a [String],
    /// Agents that wrote the code; a reviewer should be someone else.
    pub authors: &'a [String],
}

pub fn route(q: &Query<'_>) -> Result<Route, RoutingError> {
    if let Some(agent) = q.explicit {
        if !q.config.agents.contains_key(agent) {
            return Err(RoutingError::Unknown(agent.into()));
        }
        if let Some(reason) = q.blocker(agent) {
            return Err(RoutingError::Unsuitable {
                agent: agent.into(),
                role: q.role,
                reason,
            });
        }
        return Ok(Route {
            agent: agent.into(),
            reasons: vec!["selected by the user".into()],
            rejected: vec![],
        });
    }
    if q.config.enabled_agents().next().is_none() {
        return Err(RoutingError::NoneEnabled);
    }

    let mut rejected = Vec::new();
    let mut ranked = Vec::new();
    for agent in q.config.agents.keys() {
        let policy = if q.escalating {
            (!q.profile.escalation.contains(agent)).then(|| "not an escalation agent".to_string())
        } else {
            q.profile
                .avoid
                .contains(agent)
                .then(|| "reserved for escalation by the profile".to_string())
        };
        match policy
            .or_else(|| q.blocker(agent))
            .or_else(|| q.used_up(agent))
        {
            Some(reason) => rejected.push(format!("{agent}: {reason}")),
            None => ranked.push((q.score(agent), agent)),
        }
    }
    // Highest score first; the name breaks ties so that results are stable.
    ranked.sort_by(|((a, _), x), ((b, _), y)| b.total_cmp(a).then_with(|| x.cmp(y)));
    let mut ranked = ranked.into_iter();
    let Some(((best, reasons), agent)) = ranked.next() else {
        return Err(RoutingError::NoneSuitable {
            role: q.role,
            rejected,
        });
    };
    rejected
        .extend(ranked.map(|((score, _), a)| format!("{a}: scored {score:.1}, below {best:.1}")));
    Ok(Route {
        agent: agent.clone(),
        reasons,
        rejected,
    })
}

impl Query<'_> {
    /// A hard reason not to use this agent, if there is one.
    fn blocker(&self, agent: &str) -> Option<String> {
        let config = &self.config.agents[agent];
        if !config.enabled {
            return Some("disabled".into());
        }
        if self.exclude.iter().any(|a| a == agent) {
            return Some("already failed this step".into());
        }
        if !config.roles.is_empty() && !config.roles.contains(&self.role) {
            return Some(format!("not configured for the {} role", self.role));
        }
        let Some(candidate) = self.candidates.get(agent) else {
            return Some("not probed".into());
        };
        let missing: Vec<_> = self
            .role
            .required_capabilities()
            .iter()
            .filter(|c| !candidate.capabilities.contains(c))
            .map(|c| c.as_str())
            .collect();
        if !missing.is_empty() {
            return Some(format!("lacks {}", missing.join(", ")));
        }
        candidate.unavailable.clone()
    }

    fn reliable_and_cheaper(&self, agent: &str) -> Option<&str> {
        let tier = self.config.agents[agent].cost_tier;
        let usable = |id: &str| {
            !self.profile.avoid.iter().any(|a| a == id)
                && self.blocker(id).is_none()
                && self.used_up(id).is_none()
                && !(self.role == Role::Reviewer && self.authors.iter().any(|a| a == id))
        };
        self.candidates
            .iter()
            .find(|(id, c)| {
                self.config.agents[*id].cost_tier < tier && c.history.is_reliable() && usable(id)
            })
            .map(|(id, _)| id.as_str())
    }

    /// Not applied to an agent that the user names, who may know better.
    fn used_up(&self, agent: &str) -> Option<String> {
        let p = self.candidates.get(agent)?.quota.as_ref()?;
        let until = p.resets_at.map_or(String::new(), |at| {
            format!(" until {}", at.format("%Y-%m-%d %H:%M UTC"))
        });
        let window = p.window.replace('_', " ");
        (p.limited || p.used_percent >= 100.0)
            .then(|| format!("its {window} limit is used up{until}"))
    }

    /// Average points of the agents that have a record, if it is a good one.
    fn peers(&self) -> f64 {
        let enabled = self
            .candidates
            .iter()
            .filter(|(id, _)| self.config.agents[*id].enabled);
        let known: Vec<f64> = enabled.filter_map(|(_, c)| c.history.points()).collect();
        (known.iter().sum::<f64>() / known.len().max(1) as f64).max(0.0)
    }

    fn score(&self, agent: &str) -> (f64, Vec<String>) {
        let config = &self.config.agents[agent];
        let candidate = &self.candidates[agent];
        let mut score = 0.0;
        let mut reasons = Vec::new();
        let mut add = |points: f64, why: String| {
            if points != 0.0 {
                score += points;
                reasons.push(format!("{points:+.1} {why}"));
            }
        };

        let preferred = self.profile.roles.get(&self.role);
        let h = &candidate.history;
        if let Some(rank) = preferred.and_then(|list| list.iter().position(|a| a == agent)) {
            if h.is_unreliable() {
                add(
                    -1.0,
                    "preferred, but its work mostly did not hold up".into(),
                );
            } else {
                add(
                    20.0 - rank as f64 * 3.0,
                    format!("preferred for {} (#{})", self.role, rank + 1),
                );
            }
        }

        // Harder work and thinking roles benefit more from a stronger agent.
        let demand = match self.assessment.complexity {
            Level::Low => 0.5,
            Level::Medium => 1.0,
            Level::High => 2.0,
        } + if self.assessment.risk == Level::High {
            0.5
        } else {
            0.0
        } + if matches!(self.role, Role::Planner | Role::Reviewer) {
            0.5
        } else {
            0.0
        } - if matches!(self.role, Role::Explorer | Role::Summariser) {
            0.5
        } else {
            0.0
        };
        add(
            f64::from(config.strength) * demand,
            format!("strength {}", config.strength),
        );

        let price = match config.cost_tier {
            CostTier::Free => 0.0,
            CostTier::Low => 1.0,
            CostTier::Subscription => 1.5,
            CostTier::Medium => 3.0,
            CostTier::High => 5.0,
        };
        add(
            -price * self.profile.cost_weight,
            format!("{} cost", config.cost_tier),
        );

        if let Some(p) = &candidate.quota
            && p.used_percent > SPARE_FROM
        {
            let window = p.window.replace('_', " ");
            add(
                SPARE_FROM - p.used_percent,
                format!("{:.0}% of its {window} limit is used", p.used_percent),
            );
        }

        // What is easy and has worked does not need the most expensive agent.
        let easy = self.assessment.complexity < Level::High && self.assessment.risk < Level::High;
        if config.cost_tier == CostTier::High
            && easy
            && !self.escalating
            && let Some(cheaper) = self.reliable_and_cheaper(agent)
        {
            add(
                -10.0,
                format!("{cheaper} costs less and is reliable for this"),
            );
        }

        match h.points() {
            Some(points) => {
                let text = format!("{} of {} {} steps held up", h.successes, h.samples, h.basis);
                add(points, text);
            }
            // An agent without a record is not worse than the others because
            // of theirs, or it would never get one.
            None => add(
                self.peers(),
                format!("assumed to be like the others until {MIN_SAMPLES} results are known"),
            ),
        }
        let missing = self
            .assessment
            .capabilities
            .difference(&candidate.capabilities);
        if self.role.writes() {
            for capability in missing {
                add(
                    -3.0,
                    format!("lacks {capability}, which helps with this task"),
                );
            }
        }
        if self.role == Role::Reviewer && self.authors.iter().any(|a| a == agent) {
            add(-50.0, "wrote this change".into());
        }
        // Automation should not stop for a person while an agent can continue.
        if candidate.capabilities.contains(&Capability::ManualHandoff) {
            add(-30.0, "needs manual work".into());
        }
        (score, reasons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::classify;

    struct Fixture {
        config: Config,
        candidates: BTreeMap<String, Candidate>,
        assessment: Assessment,
    }

    fn fixture(task: &str) -> Fixture {
        let toml = r#"
            [providers.p]
            base_url = "https://example.com/v1"
            [agents.cheap]
            adapter = "model"
            provider = "p"
            model = "m"
            enabled = true
            cost_tier = "low"
            strength = 2
            [agents.claude]
            enabled = true
            [agents.codex]
            enabled = true
            [agents.copilot]
            enabled = true
        "#;
        let config = Config::load(&[("t".into(), toml.into())]).unwrap();
        let candidates = config
            .agents
            .iter()
            .map(|(id, a)| {
                (
                    id.clone(),
                    Candidate {
                        capabilities: a.adapter.capabilities(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        Fixture {
            config,
            candidates,
            assessment: classify(task, false),
        }
    }

    impl Fixture {
        fn query<'a>(&'a self, profile: &str, role: Role) -> Query<'a> {
            Query {
                config: &self.config,
                profile: &self.config.profiles[profile],
                role,
                assessment: &self.assessment,
                candidates: &self.candidates,
                explicit: None,
                escalating: false,
                exclude: &[],
                authors: &[],
            }
        }
    }

    #[test]
    fn economy_avoids_claude_except_for_escalation_or_explicit_choice() {
        let f = fixture("Redesign the distributed engine architecture");
        let mut q = f.query("economy", Role::Implementer);
        assert_ne!(route(&q).unwrap().agent, "claude");
        q.escalating = true;
        assert_eq!(route(&q).unwrap().agent, "claude");
        q.escalating = false;
        q.explicit = Some("claude");
        assert_eq!(route(&q).unwrap().agent, "claude");
    }

    #[test]
    fn claude_led_plans_with_claude_and_reviews_with_someone_else() {
        let f = fixture("Implement the new architecture");
        assert_eq!(
            route(&f.query("claude-led", Role::Planner)).unwrap().agent,
            "claude"
        );
        assert_eq!(
            route(&f.query("claude-led", Role::Reviewer)).unwrap().agent,
            "codex"
        );
    }

    #[test]
    fn reviewer_differs_from_the_author_even_when_the_author_is_preferred() {
        let f = fixture("Add pagination");
        let authors = ["codex".to_string()];
        let q = Query {
            authors: &authors,
            ..f.query("claude-led", Role::Reviewer)
        };
        assert_ne!(route(&q).unwrap().agent, "codex");
    }

    #[test]
    fn missing_capabilities_block_even_an_explicit_choice() {
        let f = fixture("Review my changes");
        let q = Query {
            explicit: Some("copilot"),
            ..f.query("balanced", Role::Reviewer)
        };
        let error = route(&q).unwrap_err().to_string();
        assert!(error.contains("read_only_mode"), "{error}");
    }

    #[test]
    fn unavailable_and_failed_agents_fall_through_with_reasons() {
        let mut f = fixture("Add pagination");
        f.candidates.get_mut("codex").unwrap().unavailable = Some("not logged in".into());
        let exclude = ["cheap".to_string(), "claude".to_string()];
        let q = Query {
            exclude: &exclude,
            ..f.query("balanced", Role::Implementer)
        };
        let r = route(&q).unwrap();
        assert_eq!(r.agent, "copilot");
        assert!(
            r.rejected.contains(&"codex: not logged in".to_string()),
            "{:?}",
            r.rejected
        );
    }

    #[test]
    fn history_counts_only_after_enough_samples() {
        let mut f = fixture("Add pagination");
        let before = route(&f.query("economy", Role::Implementer)).unwrap().agent;
        let set = |f: &mut Fixture, samples| {
            f.candidates.get_mut(&before).unwrap().history = History {
                samples,
                successes: 0,
                basis: "task".into(),
            };
        };
        set(&mut f, MIN_SAMPLES - 1);
        assert_eq!(
            route(&f.query("economy", Role::Implementer)).unwrap().agent,
            before
        );
        set(&mut f, MIN_SAMPLES * 4);
        assert_ne!(
            route(&f.query("economy", Role::Implementer)).unwrap().agent,
            before
        );
    }

    #[test]
    fn an_agent_without_a_record_is_not_shut_out_by_good_ones() {
        let mut f = fixture("Add pagination");
        let chosen = |f: &Fixture| route(&f.query("economy", Role::Implementer)).unwrap().agent;
        let first = chosen(&f);
        for (id, c) in &mut f.candidates {
            if *id != first {
                c.history = History {
                    samples: 50,
                    successes: 45,
                    basis: "task".into(),
                };
            }
        }
        assert_eq!(chosen(&f), first, "still tried");
        f.candidates.get_mut(&first).unwrap().history = History {
            samples: 6,
            successes: 1,
            basis: "feature".into(),
        };
        assert_ne!(chosen(&f), first, "until its own results speak against it");
    }

    fn record(successes: u32, samples: u32) -> History {
        History {
            samples,
            successes,
            basis: "feature".into(),
        }
    }

    #[test]
    fn a_preference_does_not_survive_bad_results() {
        let mut f = fixture("Add pagination");
        let chosen = |f: &Fixture| {
            route(&f.query("balanced", Role::Implementer))
                .unwrap()
                .agent
        };
        f.candidates.get_mut("codex").unwrap().history = record(2, 5);
        assert_eq!(chosen(&f), "codex", "too few to say");
        f.candidates.get_mut("codex").unwrap().history = record(3, 14);
        assert_ne!(chosen(&f), "codex");
    }

    #[test]
    fn easy_work_goes_to_a_cheaper_agent_that_is_known_to_do_it_well() {
        let mut f = fixture("Refactor the cart, the orders and the invoices");
        f.assessment.complexity = Level::Medium;
        f.assessment.risk = Level::Low;
        f.config.agents.get_mut("claude").unwrap().cost_tier = CostTier::High;
        let points = |f: &Fixture| f.query("critical", Role::Implementer).score("claude").0;
        let before = points(&f);
        f.candidates.get_mut("cheap").unwrap().history = record(4, 5);
        assert!(points(&f) > before - 9.0, "four of five may be luck");
        f.candidates.get_mut("cheap").unwrap().history = record(18, 20);
        assert!(points(&f) < before - 5.0);
        f.assessment.risk = Level::High;
        let q = f.query("critical", Role::Implementer);
        assert!(
            q.score("claude")
                .1
                .iter()
                .all(|r| !r.contains("costs less"))
        );
    }

    #[test]
    fn the_most_similar_results_count_if_there_are_enough() {
        let sample = |good, kind, same_repository| Sample {
            good,
            kind: Some(kind),
            complexity: Some(Level::Low),
            same_repository,
        };
        let mut all = vec![sample(false, TaskKind::Docs, true); 9];
        all.extend(vec![sample(true, TaskKind::Bugfix, true); 4]);
        let of = |all: &[Sample]| History::similar(all, TaskKind::Bugfix, Level::High);
        assert_eq!((of(&all).samples, of(&all).basis.as_str()), (13, "task"));
        all.push(sample(true, TaskKind::Bugfix, false));
        assert_eq!((of(&all).successes, of(&all).basis.as_str()), (5, "bugfix"));
        all.push(sample(false, TaskKind::Bugfix, true));
        assert_eq!(of(&all).basis, "bugfix in this repository");
        assert_eq!((of(&all).samples, of(&all).successes), (5, 4));
    }

    #[test]
    fn a_nearly_used_up_subscription_is_spared() {
        let mut f = fixture("Add pagination");
        let chosen = |f: &Fixture| {
            route(&f.query("balanced", Role::Implementer))
                .unwrap()
                .agent
        };
        assert_eq!(chosen(&f), "codex");
        let set = |f: &mut Fixture, used_percent, limited| {
            f.candidates.get_mut("codex").unwrap().quota = Some(Pressure {
                used_percent,
                window: "five_hour".into(),
                limited,
                resets_at: None,
            });
        };
        set(&mut f, 60.0, false);
        assert_eq!(chosen(&f), "codex");
        set(&mut f, 98.0, false);
        assert_ne!(chosen(&f), "codex");
        set(&mut f, 60.0, true);
        let mut q = f.query("balanced", Role::Implementer);
        let r = route(&q).unwrap();
        assert!(
            r.rejected
                .iter()
                .any(|r| r.contains("five hour limit is used up"))
        );
        q.explicit = Some("codex");
        assert_eq!(route(&q).unwrap().agent, "codex", "the user decides");
    }

    #[test]
    fn nothing_enabled_is_a_distinct_error() {
        let mut f = fixture("x");
        f.config.agents.values_mut().for_each(|a| a.enabled = false);
        assert_eq!(
            route(&f.query("balanced", Role::General)),
            Err(RoutingError::NoneEnabled)
        );
    }
}
