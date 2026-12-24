//! Shared vocabulary: roles, capabilities and task assessment.

use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt, str::FromStr};

/// Declares a fieldless enum whose wire, CLI and config spelling are identical.
macro_rules! string_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        pub enum $name { $($(#[$vmeta])* #[serde(rename = $text)] $variant),+ }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.pad(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = String;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
                    $($text => Ok(Self::$variant),)+
                    _ => Err(format!(
                        "unknown {} '{value}' (expected one of: {})",
                        stringify!($name).to_ascii_lowercase(),
                        [$($text),+].join(", ")
                    )),
                }
            }
        }
    };
}
pub(crate) use string_enum;

string_enum! {
    /// What an agent is being asked to do within a run.
    Role {
        Explorer => "explorer",
        Planner => "planner",
        Implementer => "implementer",
        Debugger => "debugger",
        Reviewer => "reviewer",
        Summariser => "summariser",
        General => "general",
    }
}

impl Role {
    /// Whether the role is expected to modify files in the workspace.
    pub fn writes(self) -> bool {
        matches!(self, Self::Implementer | Self::Debugger)
    }

    pub fn required_capabilities(self) -> &'static [Capability] {
        if self.writes() {
            &[Capability::FileEditing]
        } else {
            &[Capability::ReadOnlyMode]
        }
    }
}

string_enum! {
    /// Something an agent adapter declares it can do.
    Capability {
        Streaming => "streaming",
        ToolExecution => "tool_execution",
        FileEditing => "file_editing",
        /// The adapter can enforce that the agent does not modify the workspace.
        ReadOnlyMode => "read_only_mode",
        SessionResume => "session_resume",
        Cancellation => "cancellation",
        StructuredOutput => "structured_output",
        Mcp => "mcp",
        Acp => "acp",
        /// Work is carried out by a person using an exported brief.
        ManualHandoff => "manual_handoff",
    }
}

pub type Capabilities = BTreeSet<Capability>;

string_enum! {
    TaskKind {
        Feature => "feature",
        Bugfix => "bugfix",
        Refactor => "refactor",
        Architecture => "architecture",
        Tests => "tests",
        Docs => "docs",
        Review => "review",
        Question => "question",
    }
}

string_enum! {
    Level {
        Low => "low",
        Medium => "medium",
        High => "high",
    }
}

string_enum! {
    /// Relative price of using an agent. `Subscription` has no marginal
    /// monetary cost but does consume a limited allowance.
    CostTier {
        Free => "free",
        Low => "low",
        Subscription => "subscription",
        Medium => "medium",
        High => "high",
    }
}

/// Deterministic assessment of a task, with the evidence that led to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assessment {
    pub kind: TaskKind,
    pub complexity: Level,
    pub risk: Level,
    /// How much the conclusions are based on.
    #[serde(default = "medium")]
    pub confidence: Level,
    /// What the work calls for beyond what a role requires anyway.
    #[serde(default)]
    pub capabilities: Capabilities,
    /// Files of the repository that the task is about.
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub estimate: Option<Estimate>,
    pub reasons: Vec<String>,
}

fn medium() -> Level {
    Level::Medium
}

/// What similar completed runs needed on average.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    pub runs: u32,
    pub sessions: f64,
    pub agent_minutes: f64,
    /// Absent if none of them had a known price.
    pub usd: Option<f64>,
}

impl Eq for Estimate {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_spelling_round_trips_through_text_and_json() {
        for role in Role::ALL {
            assert_eq!(role.as_str().parse::<Role>().unwrap(), *role);
            assert_eq!(serde_json::to_string(role).unwrap(), format!("\"{role}\""));
        }
        assert_eq!(
            "read-only-mode".parse::<Capability>().unwrap(),
            Capability::ReadOnlyMode
        );
        assert!(
            "wizard"
                .parse::<Role>()
                .unwrap_err()
                .contains("implementer")
        );
    }
}
