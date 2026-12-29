//! The interface between the agent and a database engine.
//!
//! One implementation per engine, selected by the image the agent ships in
//! (`ORIGIN_DB_ENGINE`). PostgreSQL's is `postgres::PostgresEngine`.
//!
//! The methods after `measure` are declared so that the interface is whole; each
//! comes with its own issue and answers `NotImplemented` until then.

use crate::certificate::Certificate;
use crate::error::{Error, Result};
use crate::measure::EngineReading;
use crate::scram::ScramVerifier;
use crate::walg::{Failure, Store};
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime};

/// The customer's parameters, in the engine's own names.
pub type Parameters = BTreeMap<String, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Primary,
    Standby,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// The engine accepts connections.
    Running,
    /// The engine runs but does not accept connections yet: start-up, or
    /// recovery after a crash.
    Starting,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub state: RunState,
    /// The engine's version, e.g. `18.1`.
    pub version: Option<String>,
    pub role: Option<Role>,
    /// The write-ahead log position: written on a primary, replayed on a standby.
    pub log_position: Option<String>,
    /// A primary is in sync; a standby is when it has replayed all it received.
    pub in_sync: Option<bool>,
    /// Parameters changed that wait for a restart.
    pub pending_restart: Vec<String>,
}

/// What `apply_parameters` did, so that the caller knows what still needs a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ApplyOutcome {
    /// Changed parameters the running engine has taken up through a reload.
    pub reloaded: Vec<String>,
    /// Changed parameters that take effect only after a restart.
    pub restart_required: Vec<String>,
    /// Changed parameters the engine could not be asked about: it is stopped and
    /// takes them up when it starts, or it runs but does not answer yet, and
    /// then it has been told to reload and those a reload can change apply.
    pub on_next_start: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplicationRole {
    Primary,
    Standby,
}

/// When a call at the backup location has to be over, asked while it runs.
pub type Deadline<'a> = dyn FnMut(Call) -> Instant + 'a;

/// Which bound of a call holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    /// One small object, a listing, a check.
    Small,
    /// One segment of the log, either way.
    Segment,
    /// A base backup, either way.
    BaseBackup,
}

/// A base backup the engine has taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseBackup {
    /// WAL-G's name for it.
    pub name: String,
    /// The first and the last segment of the log it needs.
    pub log_from: String,
    pub log_to: String,
    /// The end of the backup, rounded up to a full second, in seconds since
    /// 1970.
    pub restorable_from: u64,
    /// What the engine tells its cluster from every other by.
    pub cluster: String,
    /// The newest mark when the backup began, in RFC 3339; `None` for a cluster
    /// without the agent's database.
    pub mark: Option<String>,
    /// What its objects take up.
    pub size_bytes: u64,
    /// The size of the data directory.
    pub data_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreTarget {
    /// The restore's id, which is written down in what it makes.
    pub id: String,
    /// The point in time; `None` for the end of the base backup.
    pub until: Option<String>,
    /// The administrator's name, when the service names one.
    pub admin: Option<String>,
}

/// What a restore test expects of the restored data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    /// What the engine tells the source's cluster from every other by, where
    /// the backup says it.
    pub cluster: Option<String>,
    /// The newest mark is no older than this, where the backup says one, and
    /// then there is one.
    pub mark_from: Option<SystemTime>,
    /// And no newer than this.
    pub mark_to: SystemTime,
}

pub trait Engine {
    /// Makes the data directory ready, or leaves an existing one unchanged.
    /// Safe to repeat, and to run after a kill at any point of an earlier run.
    fn initialize(&mut self) -> Result<()>;
    /// Starts the engine and returns when it accepts connections.
    fn start(&mut self) -> Result<()>;
    /// A planned stop: a checkpoint first, then a fast shutdown.
    fn stop(&mut self) -> Result<()>;
    /// Makes `parameters` the whole set of the customer's parameters.
    fn apply_parameters(&mut self, parameters: &Parameters) -> Result<ApplyOutcome>;
    /// Sets the admin user's password, given as a SCRAM-SHA-256 verifier.
    fn set_admin_hash(&mut self, hash: &ScramVerifier) -> Result<()>;
    fn status(&mut self) -> Result<Status>;
    /// Replaces the certificate the engine serves to clients, without a restart.
    /// `true` when the engine is seen to serve it, `false` when it could not be
    /// asked. One it does not take is an error, and the one before stays.
    fn set_certificate(&mut self, certificate: &Certificate) -> Result<bool>;
    /// Whether the engine serves `certificate`; `None` when it cannot be asked.
    fn serves_certificate(&mut self, certificate: &Certificate) -> Option<bool>;
    /// The engine's counters, each source apart, and the customer's open
    /// connections, read within `timeout`.
    fn measure(&mut self, timeout: Duration) -> Result<EngineReading>;

    fn configure_replication(&mut self, _role: ReplicationRole) -> Result<()> {
        Err(Error::NotImplemented("configure_replication"))
    }
    fn promote(&mut self) -> Result<()> {
        Err(Error::NotImplemented("promote"))
    }
    fn rejoin(&mut self) -> Result<()> {
        Err(Error::NotImplemented("rejoin"))
    }
    /// Takes a full base backup of the running engine into `store`, and checks
    /// that it is one of this cluster and that every part of it is there. The
    /// log it needs is the caller's to check.
    fn backup(
        &mut self,
        store: &Store,
        deadline: &mut Deadline,
    ) -> std::result::Result<BaseBackup, Failure>;
    /// Recovers the fetched base backup to `target` and makes it the data
    /// directory. Safe to repeat until it has.
    fn restore(
        &mut self,
        target: &RestoreTarget,
        deadline: &mut Deadline,
    ) -> std::result::Result<(), Failure>;
    /// Recovers the fetched base backup to `until`, or to its end, for a
    /// restore test: the data stays where it is, and nothing that came with it
    /// runs. Safe to repeat until it has.
    fn recover_for_test(
        &mut self,
        until: Option<&str>,
        deadline: &mut Deadline,
    ) -> std::result::Result<(), Failure>;
    /// Checks that the recovered data holds what is `expected`, and that the
    /// engine takes a write on it. `data_until` becomes the newest mark in the
    /// data, when there is one, and `checked` is called after each part. No
    /// engine runs when it returns.
    fn check_restored(
        &mut self,
        expected: &Expected,
        data_until: &mut Option<String>,
        deadline: &mut Deadline,
        checked: &mut dyn FnMut(),
    ) -> std::result::Result<(), Failure>;
    fn upgrade_major(&mut self) -> Result<()> {
        Err(Error::NotImplemented("upgrade_major"))
    }
}
