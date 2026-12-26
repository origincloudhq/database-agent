//! The agent's client of the managed database service: it reads the desired
//! state and reports how the engine is.
//!
//! A thread of its own does the talking (`reporter`), so that a slow or
//! unreachable service never holds up the engine. Nothing here changes the
//! engine: what was read is handed to the agent's main loop.

mod api;
mod client;
mod reporter;

pub use api::{DesiredState, Health, Report};
pub use client::{Client, Failure};
pub use reporter::{Details, Handle, Source, Timings, spawn};
