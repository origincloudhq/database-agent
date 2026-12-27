//! The agent's client of the managed database service: it reads the desired
//! state, reports how the engine is, and gets the engine's certificate.
//!
//! A thread of its own reads and reports (`reporter`), so that a slow or
//! unreachable service never holds up the engine, and another asks for
//! certificates (`certifier`), so that a certificate that cannot be had holds up
//! neither. Nothing here changes the
//! engine: what was read is handed to the agent's main loop.

mod api;
mod certifier;
mod client;
mod reporter;
mod timings;

pub use api::{DesiredAdmin, DesiredState, Health, Issued, Report};
pub use certifier::{Certifier, spawn_certifier};
pub use client::{Client, Failure};
pub use reporter::{Details, Handle, Source, spawn};
pub use timings::Timings;
