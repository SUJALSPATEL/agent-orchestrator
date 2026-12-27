//! Everything that touches the user's machine on behalf of a run: supervised
//! child processes, isolated workspaces and the execution of real checks.

pub mod git;
pub mod github;
pub mod integrity;
pub mod process;
pub mod survey;
pub mod verify;
pub mod workspace;

pub use git::{GitError, Repo};
pub use process::{Finished, ProcessError, ProcessSpec};
pub use workspace::{Snapshot, Workspace};
