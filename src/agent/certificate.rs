//! The certificate the running engine serves: the new ones the service signed
//! are put in place, and only what a handshake showed is reported.

use crate::certificate::Certificate;
use crate::engine::Engine;
use crate::log;
use crate::postgres::PostgresEngine;
use crate::service::{self, Certifier, Client, Handle, Timings};
use std::time::{Duration, Instant};

/// Between two looks for an engine that could not be asked.
const CHECK_AGAIN: Duration = Duration::from_secs(1);

pub struct ServedCertificate {
    certifier: Certifier,
    /// In place, and not yet seen to be served.
    unconfirmed: Option<Certificate>,
    check: Instant,
}

impl ServedCertificate {
    /// `stored` is the one on the volume.
    pub fn start(client: Client, stored: Option<Certificate>) -> Self {
        let certifier = service::spawn_certifier(
            client,
            stored.as_ref().map(Certificate::renew_after),
            Timings::default(),
            Box::new(log::info),
        );
        Self {
            certifier,
            unconfirmed: stored,
            check: Instant::now(),
        }
    }

    /// Puts a new certificate in place, and reports the one the engine serves.
    pub fn apply(&mut self, engine: &mut PostgresEngine, handle: &Handle) {
        if let Some(new) = self.certifier.take() {
            match engine.set_certificate(&new) {
                Ok(served) => {
                    log::info(&format!(
                        "a new certificate is in place, it expires at {}",
                        new.expires_at()
                    ));
                    self.certifier.accepted(new.renew_after());
                    if served {
                        handle.set_certificate(Some(new.expires_at()));
                        self.unconfirmed = None;
                    } else {
                        self.unconfirmed = Some(new);
                    }
                }
                Err(e) => {
                    log::info(&format!("the new certificate is not in place: {e}"));
                    self.certifier.rejected();
                }
            }
        }
        let Some(certificate) = &self.unconfirmed else {
            return;
        };
        if Instant::now() < self.check || !engine.is_child_alive().unwrap_or(false) {
            return;
        }
        self.check = Instant::now() + CHECK_AGAIN;
        match engine.serves_certificate(certificate) {
            Some(true) => {
                handle.set_certificate(Some(certificate.expires_at()));
                self.unconfirmed = None;
            }
            Some(false) => {
                log::info(
                    "the engine does not serve the certificate in place: another is asked for",
                );
                handle.set_certificate(None);
                self.certifier.rejected();
                self.unconfirmed = None;
            }
            None => {}
        }
    }
}
