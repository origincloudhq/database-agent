//! The database's backups, in a bucket of its own. So far: the engine's log,
//! archived continuously under `log/`.
//!
//! PostgreSQL's `archive_command` is this agent (`push`), which does nothing
//! until the database service has named a location; so the engine archives from
//! the moment of that on, without a restart. The running agent keeps the
//! location on the volume, closes a segment of the log every minute and says in
//! its reports how far the archive got (`archive`).
//!
//! No name of a bucket, no credential and no text of the engine's or of
//! WAL-G's is in a report, and none of the first two in the log.

mod archive;
mod location;
mod push;
mod reason;

pub use archive::{Archive, ArchiveReport, close_segments};
pub use location::Location;
pub use push::{archive_segment, resume, stop_by};
pub use reason::Reason;
