//! Domain layer of the orchestrator.
//!
//! Everything in this crate is deterministic and free of I/O so that routing,
//! permission and workflow decisions can be tested exhaustively without agents,
//! networks or a filesystem.

pub mod budget;
pub mod change;
pub mod classify;
pub mod config;
pub mod domain;
pub mod event;
pub mod handoff;
pub mod permission;
pub mod quota;
pub mod redact;
pub mod routing;
pub mod run;
pub mod rust_tests;
pub mod state;
pub mod testing;
pub mod usage;
pub mod verification;

pub use config::Config;
pub use domain::*;
pub use event::{Event, EventKind};
pub use run::RunRecord;
pub use state::RunState;
pub use usage::{Cost, Usage};
