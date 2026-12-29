//! What the service's requests carry. Fields it adds later are ignored.

use crate::backup::{ArchiveReport, BackupReport, DesiredBackup, Location};
use crate::config::ParamValue;
use crate::engine::{Parameters, RunState};
use crate::measure::Measurements;
use crate::restore::{DesiredRestore, RestoreReport};
use crate::restore_test::TestReport;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `GET /v1/agent/desiredState`.
#[derive(Clone, Deserialize)]
pub struct DesiredState {
    pub engine: String,
    /// The major version.
    pub engine_version: String,
    /// The whole set the customer chose.
    pub parameters: BTreeMap<String, ParamValue>,
    /// The administrator the customer logs in as, once the database has one.
    pub admin: Option<DesiredAdmin>,
    /// Where the database is backed up to, once it has a location.
    pub backup_location: Option<Location>,
    /// The base backups asked for.
    #[serde(default)]
    pub backups: Vec<DesiredBackup>,
    /// What a new database's data is restored from.
    pub restore: Option<DesiredRestore>,
    /// A backup to restore only to check it. With it the instance is no
    /// database's: `admin`, `backup_location`, `backups` and `restore` are not
    /// used.
    #[serde(default)]
    pub restore_test: Option<DesiredRestore>,
}

#[derive(Clone, Deserialize)]
pub struct DesiredAdmin {
    pub user: String,
    /// Names the password. Only it says whether the password changed.
    pub password_version: String,
    /// Left out when the agent has it already, or when the service cannot read it.
    pub password_verifier: Option<String>,
}

// Not derived: the verifier is not printed.
impl std::fmt::Debug for DesiredAdmin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesiredAdmin")
            .field("user", &self.user)
            .field("password_version", &self.password_version)
            .finish_non_exhaustive()
    }
}

impl DesiredState {
    pub fn parameter_texts(&self) -> Parameters {
        self.parameters
            .iter()
            .map(|(k, v)| (k.clone(), v.to_text()))
            .collect()
    }
}

// Not derived: no value of a parameter is printed.
impl std::fmt::Debug for DesiredState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesiredState")
            .field("engine", &self.engine)
            .field("engine_version", &self.engine_version)
            .field("parameters", &self.parameters.keys().collect::<Vec<_>>())
            .field("admin", &self.admin)
            .field("backup_location", &self.backup_location)
            .field("backups", &self.backups)
            .field("restore", &self.restore)
            .field("restore_test", &self.restore_test)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Healthy,
    /// The engine runs, but not as desired, or the agent cannot ask it.
    Degraded,
    /// The engine accepts no connections.
    Unavailable,
}

/// The body of `POST /v1/agent/certificates`.
#[derive(Serialize)]
pub struct SigningRequest<'a> {
    pub certificate_signing_request: &'a str,
}

/// Its answer.
#[derive(Deserialize)]
pub struct Issued {
    /// The server's certificate, then each intermediate.
    pub certificate_chain: String,
    pub renew_after: String,
}

/// `POST /v1/agent/reports`. It holds no value of a parameter and no text of
/// the engine's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub state: RunState,
    pub health: Health,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_minor_version: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending_restart: Vec<String>,
    /// The version of the administrator's password set since the agent started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_password_version: Option<String>,
    /// When the certificate the engine serves expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate_expires_at: Option<String>,
    /// The archive of the log, once the database has a backup location.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive: Option<ArchiveReport>,
    /// The base backups asked for, once the database has a backup location.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backups: Option<Vec<BackupReport>>,
    /// The restore the desired state asks for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestoreReport>,
    /// The restore test the desired state asks for. With it the report has
    /// `state`, `health` and nothing else.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_test: Option<TestReport>,
    /// What the agent measured, in the contract's names and integers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measurements: Option<Measurements>,
}

impl Report {
    /// A report within the service's rules, whatever the engine answered.
    pub fn new(
        major: u32,
        state: RunState,
        degraded: bool,
        version: Option<&str>,
        pending_restart: Vec<String>,
    ) -> Self {
        let running = state == RunState::Running;
        Report {
            state,
            health: match (running, degraded) {
                (false, _) => Health::Unavailable,
                (true, true) => Health::Degraded,
                (true, false) => Health::Healthy,
            },
            engine_minor_version: running.then(|| minor_version(major, version)),
            pending_restart: pending_restart
                .into_iter()
                .filter(|n| {
                    !n.is_empty()
                        && n.len() <= 63
                        && n.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
                })
                .take(200)
                .collect(),
            admin_password_version: None,
            certificate_expires_at: None,
            archive: None,
            backups: None,
            restore: None,
            restore_test: None,
            measurements: None,
        }
    }
}

/// The major version, a dot, and numbers separated by dots. A version that is
/// not of that shape, as of a pre-release, is reported as the major's first.
fn minor_version(major: u32, version: Option<&str>) -> String {
    let numbers = |s: &str| {
        s.split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    match version {
        Some(v) if v.strip_prefix(&format!("{major}.")).is_some_and(numbers) => v.to_owned(),
        _ => format!("{major}.0"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_keeps_the_services_rules() {
        let r = Report::new(18, RunState::Starting, true, Some("18.4"), vec![]);
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"state":"starting","health":"unavailable"}"#
        );
        let r = Report::new(
            19,
            RunState::Running,
            false,
            Some("19beta1"),
            vec!["max_connections".into(), "no good".into(), "a".repeat(64)],
        );
        assert_eq!(r.engine_minor_version.as_deref(), Some("19.0"));
        assert_eq!(r.pending_restart, ["max_connections"]);
        let many = (0..300).map(|i| format!("{i:a>63}")).collect();
        let r = Report::new(18, RunState::Running, true, Some("18.4.1"), many);
        assert_eq!(r.pending_restart.len(), 200);
        assert!(serde_json::to_vec(&r).unwrap().len() <= 16 * 1024);
    }
}
