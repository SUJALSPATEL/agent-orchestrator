//! Everything that touches the user's machine on behalf of a run: supervised
//! child processes, isolated git worktrees and the execution of real checks.

pub mod git;
pub mod github;
pub mod integrity;
pub mod process;
pub mod survey;
pub mod verify;

pub use git::{GitError, Repo};
pub use process::{Finished, ProcessError, ProcessSpec};
