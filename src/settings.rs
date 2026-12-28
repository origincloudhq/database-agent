//! Where the agent finds things. The image sets all of it; tests point it
//! elsewhere.

use crate::error::{Error, Result};
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Settings {
    /// `postgresql` is the only engine so far.
    pub engine: String,
    /// The engine's major version, which the image fixes.
    pub major: u32,
    /// The engine's programs.
    pub bin_dir: PathBuf,
    /// The volume's mount point.
    pub data_root: PathBuf,
    /// The engine's socket directory; the superuser connects only here.
    pub run_dir: PathBuf,
    /// The operating-system user the engine and the agent run as.
    pub service_user: String,
    pub config_path: PathBuf,
    /// How long a planned stop may take. The container gets 30 seconds.
    pub stop_grace: Duration,
    pub walg: PathBuf,
    /// How long one small call of WAL-G may take: one object, a listing, a check.
    pub walg_timeout: Duration,
    /// How long WAL-G may take for one segment of the log.
    pub walg_segment_timeout: Duration,
}

impl Settings {
    pub fn from_env() -> Result<Self> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let engine = get("ORIGIN_DB_ENGINE").ok_or_else(|| {
            Error::Config("ORIGIN_DB_ENGINE is not set: the image names its engine".into())
        })?;
        let major: u32 = get("ORIGIN_DB_ENGINE_MAJOR")
            .ok_or_else(|| {
                Error::Config(
                    "ORIGIN_DB_ENGINE_MAJOR is not set: the image names its engine's version"
                        .into(),
                )
            })?
            .parse()
            .map_err(|_| Error::Config("ORIGIN_DB_ENGINE_MAJOR is not a number".into()))?;
        let stop_grace =
            match get("ORIGIN_DB_STOP_GRACE_SECS") {
                Some(s) => Duration::from_secs(s.parse().map_err(|_| {
                    Error::Config("ORIGIN_DB_STOP_GRACE_SECS is not a number".into())
                })?),
                None => Duration::from_secs(25),
            };
        let walg_timeout = match get("ORIGIN_DB_WALG_TIMEOUT_SECS") {
            Some(s) => Duration::from_secs(s.parse().map_err(|_| {
                Error::Config("ORIGIN_DB_WALG_TIMEOUT_SECS is not a number".into())
            })?),
            None => Duration::from_secs(20),
        };
        let walg_segment_timeout = match get("ORIGIN_DB_WALG_SEGMENT_TIMEOUT_SECS") {
            Some(s) => Duration::from_secs(s.parse().map_err(|_| {
                Error::Config("ORIGIN_DB_WALG_SEGMENT_TIMEOUT_SECS is not a number".into())
            })?),
            None => Duration::from_secs(60),
        };
        Ok(Self {
            walg_segment_timeout,
            walg: get("ORIGIN_DB_WALG")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/usr/local/bin/wal-g")),
            walg_timeout,
            bin_dir: get("ORIGIN_DB_BIN_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(format!("/usr/lib/postgresql/{major}/bin"))),
            data_root: get("ORIGIN_DB_DATA_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/var/lib/postgresql")),
            run_dir: get("ORIGIN_DB_RUN_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/run/postgresql")),
            service_user: get("ORIGIN_DB_SERVICE_USER").unwrap_or_else(|| "postgres".into()),
            config_path: get("ORIGIN_DB_AGENT_CONFIG")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/etc/origin/database-agent.json")),
            engine,
            major,
            stop_grace,
        })
    }

    /// The environment from which `from_env` reads these settings again, in a
    /// program the engine starts.
    pub fn environment(&self) -> Vec<(&'static str, OsString)> {
        let mut environment: Vec<(&'static str, OsString)> = vec![
            ("ORIGIN_DB_ENGINE", self.engine.clone().into()),
            ("ORIGIN_DB_ENGINE_MAJOR", self.major.to_string().into()),
            ("ORIGIN_DB_WALG", self.walg.clone().into()),
            ("ORIGIN_DB_BIN_DIR", self.bin_dir.clone().into()),
            ("ORIGIN_DB_DATA_ROOT", self.data_root.clone().into()),
            ("ORIGIN_DB_RUN_DIR", self.run_dir.clone().into()),
            ("ORIGIN_DB_AGENT_CONFIG", self.config_path.clone().into()),
            (
                "ORIGIN_DB_WALG_TIMEOUT_SECS",
                self.walg_timeout.as_secs().to_string().into(),
            ),
            (
                "ORIGIN_DB_WALG_SEGMENT_TIMEOUT_SECS",
                self.walg_segment_timeout.as_secs().to_string().into(),
            ),
        ];
        // The trusted certificates, where they are not the system's.
        if let Some(file) = std::env::var_os("SSL_CERT_FILE") {
            environment.push(("SSL_CERT_FILE", file));
        }
        environment
    }
}
