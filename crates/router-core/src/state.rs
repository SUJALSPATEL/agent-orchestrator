//! The workflow state machine.
//!
//! The engine may only move a run along an edge accepted by
//! [`RunState::can_transition_to`]; the store refuses to persist anything else.

use crate::domain::string_enum;
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

string_enum! {
    RunState {
        Created => "created",
        /// Inspecting the repository, classifying the task, creating the worktree.
        Discovering => "discovering",
        Exploring => "exploring",
        Planning => "planning",
        AwaitingPlanApproval => "awaiting_plan_approval",
        Implementing => "implementing",
        /// A person is carrying out an exported brief in the worktree.
        AwaitingHandoff => "awaiting_handoff",
        Testing => "testing",
        Repairing => "repairing",
        Reviewing => "reviewing",
        /// Single-role, read-only runs: the agent's answer is the result.
        Answering => "answering",
        AwaitingFinalApproval => "awaiting_final_approval",
        Integrating => "integrating",
        Completed => "completed",
        /// Automation has stopped; the workspace is preserved for a person.
        NeedsAttention => "needs_attention",
        Rejected => "rejected",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

impl RunState {
    /// The run is finished and can never be continued.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Rejected)
    }

    /// Automation stopped early, but the run can be resumed.
    pub fn is_stopped(self) -> bool {
        matches!(self, Self::NeedsAttention | Self::Failed | Self::Cancelled)
    }

    /// The run is waiting for a decision or for manual work.
    pub fn is_waiting(self) -> bool {
        matches!(
            self,
            Self::AwaitingPlanApproval | Self::AwaitingHandoff | Self::AwaitingFinalApproval
        )
    }

    /// An engine should currently be driving this run.
    pub fn is_active(self) -> bool {
        !(self.is_terminal() || self.is_stopped() || self.is_waiting())
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use RunState::*;
        if self.is_terminal() || self == next {
            return false;
        }
        match next {
            Failed | NeedsAttention => self.is_active(),
            Cancelled => self != Cancelled,
            Rejected => self.is_waiting() || self.is_stopped(),
            // A decision that was still to be made is still to be made.
            _ if self.is_stopped() => next != Created && !next.is_stopped() && next != Completed,
            _ => match self {
                Created => next == Discovering,
                Discovering => matches!(next, Exploring | Planning | Implementing | Answering),
                Exploring => matches!(next, Planning | Implementing),
                Planning => matches!(next, AwaitingPlanApproval | Implementing),
                // Rejecting a plan with feedback sends it back to the planner.
                AwaitingPlanApproval => matches!(next, Planning | Implementing),
                Implementing | Repairing => matches!(next, AwaitingHandoff | Testing),
                AwaitingHandoff => next == Testing,
                Testing => matches!(next, Repairing | Reviewing | AwaitingFinalApproval),
                Reviewing => matches!(next, Repairing | AwaitingFinalApproval),
                Answering => next == Completed,
                // Requesting changes at the final gate starts another repair.
                AwaitingFinalApproval => matches!(next, Integrating | Repairing),
                Integrating => matches!(next, Completed | AwaitingFinalApproval),
                Completed | NeedsAttention | Rejected | Failed | Cancelled => false,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RunState::*;

    #[test]
    fn integration_is_only_reachable_from_final_approval_or_an_interrupted_integration() {
        for from in RunState::ALL {
            let expected = *from == AwaitingFinalApproval || from.is_stopped();
            assert_eq!(from.can_transition_to(Integrating), expected, "{from}");
        }
    }

    #[test]
    fn unverified_work_never_reaches_approval() {
        assert!(!Implementing.can_transition_to(AwaitingFinalApproval));
        assert!(!Implementing.can_transition_to(Reviewing));
        assert!(!Repairing.can_transition_to(Reviewing));
    }

    #[test]
    fn terminal_states_are_final_and_every_active_state_can_fail_or_be_cancelled() {
        for state in RunState::ALL {
            if state.is_terminal() {
                assert!(RunState::ALL.iter().all(|n| !state.can_transition_to(*n)));
            }
            if state.is_active() {
                assert!(state.can_transition_to(Failed) && state.can_transition_to(Cancelled));
            }
        }
    }
}
