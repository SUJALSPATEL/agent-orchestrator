//! The workflow engine: the only component that decides what happens next.
//!
//! [`App`] locates data and configuration, [`Engine`] offers the operations
//! that every client (CLI, HTTP API) is built on, and the driver behind it
//! moves a run from phase to phase, persisting each step before the next.

mod app;
mod checks;
pub mod doctor;
mod driver;
mod engine;
mod retention;
mod step;

pub use app::{App, LoadedConfig, Paths};
pub use engine::{Choice, Engine, EngineError, Execution};
pub use retention::Pruned;
