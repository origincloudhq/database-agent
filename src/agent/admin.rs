//! The administrator's password as the database service desires it. Its version
//! says whether it changed; the verifier is kept until the engine has it.

use crate::engine::Engine;
use crate::log;
use crate::postgres::PostgresEngine;
use crate::scram::ScramVerifier;
use crate::service::{DesiredAdmin, Handle};
use std::time::{Duration, Instant};

const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

struct Pending {
    user: String,
    version: String,
    verifier: ScramVerifier,
}

#[derive(Default)]
pub struct AdminPassword {
    /// The service has named an administrator, or its password was set earlier.
    managed: bool,
    /// Set since the agent started.
    set: Option<String>,
    pending: Option<Pending>,
    /// When to try again, and how long the wait after that.
    retry: Option<(Instant, Duration)>,
    /// A version whose verifier was refused, logged once.
    refused: Option<String>,
}

impl AdminPassword {
    /// `managed` when the service's password was set on this volume before.
    pub fn new(managed: bool) -> Self {
        Self {
            managed,
            ..Self::default()
        }
    }

    pub fn is_managed(&self) -> bool {
        self.managed
    }

    /// Takes in what a desired state says.
    pub fn desire(&mut self, desired: Option<&DesiredAdmin>) {
        let Some(admin) = desired else {
            // None: no password is set and none is changed.
            self.pending = None;
            return;
        };
        self.managed = true;
        let version = &admin.password_version;
        if self.set.as_ref() == Some(version) {
            self.pending = None;
            return;
        }
        let held = self.pending.as_ref().map(|p| &p.version) == Some(version);
        let Some(text) = &admin.password_verifier else {
            // The service cannot read it now: one of another version is of no use.
            if !held {
                self.pending = None;
            }
            return;
        };
        match ScramVerifier::parse(text) {
            Ok(verifier) => {
                if !held {
                    self.retry = None;
                }
                self.pending = Some(Pending {
                    user: admin.user.clone(),
                    version: version.clone(),
                    verifier,
                });
            }
            Err(e) => {
                self.pending = None;
                if self.refused.as_ref() != Some(version) {
                    log::info(&format!("the admin password is not set: {e}"));
                    self.refused = Some(version.clone());
                }
            }
        }
    }

    /// Sets the password that waits, once the engine takes it.
    pub fn apply(&mut self, engine: &mut PostgresEngine, handle: &Handle) {
        let Some(pending) = &self.pending else {
            return;
        };
        if self.retry.is_some_and(|(at, _)| Instant::now() < at) {
            return;
        }
        engine.set_admin_user(&pending.user);
        // Recorded first: a kill in between must not leave the file's to be set.
        let set = engine
            .record_service_admin()
            .and_then(|()| engine.set_admin_hash(&pending.verifier));
        match set {
            Ok(()) => {
                log::info(&format!(
                    "the admin password of version {:?} was set",
                    pending.version
                ));
                handle.set_admin_password_version(&pending.version);
                self.set = Some(pending.version.clone());
                self.pending = None;
                self.retry = None;
            }
            Err(e) => {
                if self.retry.is_none() {
                    log::info(&format!(
                        "the admin password is not set yet, the engine keeps the old one: {e}"
                    ));
                }
                let wait = self.retry.map_or(RETRY_FIRST, |(_, wait)| wait);
                self.retry = Some((Instant::now() + wait, (wait * 2).min(RETRY_MAX)));
            }
        }
    }
}
