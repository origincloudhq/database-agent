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
    /// Of a restore test: the volume is not empty, or another test's.
    VolumeInUse,
    /// Of a restore test: a file the backup or the restored data names is not there.
    FilesMissing,
    /// Of a restore test: the data is another cluster's, or of another time.
    WrongData,
    /// Of a restore test: a checksum is wrong, or a table cannot be read.
    DataDamaged,
    /// Of a restore test: the engine runs and does not take a write.
    WriteFailed,
    Internal,
}

impl std::fmt::Display for Reason {
    /// The code itself.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.serialize(f)
    }
}
