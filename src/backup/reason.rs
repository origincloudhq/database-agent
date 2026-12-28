//! The contract's codes for why something of the backups failed.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    StorageUnreachable,
    StorageRefused,
    LocationChanged,
    LogConflict,
    DataMissing,
    LogMissing,
    Incomplete,
    BackupMissing,
    WrongEngine,
    TargetUnreachable,
    VolumeTooSmall,
    EngineUnavailable,
    Unsupported,
    TimedOut,
    Internal,
}

impl std::fmt::Display for Reason {
    /// The code itself.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.serialize(f)
    }
}
