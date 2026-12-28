//! TLS of the engine's network connections: the certificate on the volume,
//! outside the data directory, so that no backup holds its key, and the file of
//! settings that turns TLS on once there is one. `pg_hba.conf` takes no network
//! connection without TLS, so before the first certificate there is none.

use super::PostgresEngine;
use super::params;
use crate::certificate::{self, Certificate, Served};
use crate::error::{Error, Result};
use crate::files;
use crate::log;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Where the engine listens, as the agent reaches it over TCP.
const ENGINE: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5432);
/// How long the engine may take to serve a certificate it was told to load.
const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);

impl PostgresEngine {
    fn tls_dir(&self) -> PathBuf {
        self.settings.data_root.join("tls")
    }

    fn certificate_path(&self) -> PathBuf {
        self.tls_dir().join("server.pem")
    }

    /// Where a pair is set aside that the engine did not start with, for no
    /// reason it named.
    fn set_aside_path(&self) -> PathBuf {
        self.tls_dir().join("server.pem.bad")
    }

    /// The certificate on the volume, when there is one the engine can be given.
    pub fn stored_certificate(&self) -> Option<Certificate> {
        let path = self.certificate_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => Zeroizing::new(text),
            Err(e) if e.kind() == ErrorKind::NotFound => return None,
            Err(e) => {
                log::info(&format!("read {}: {e}", path.display()));
                return None;
            }
        };
        Certificate::parse(&text)
            .inspect_err(|e| log::info(&format!("{}: {e}", path.display())))
            .ok()
    }

    /// Writes the settings that turn TLS on or off, when there is a cluster.
    pub(super) fn write_tls_configuration(&self, on: bool) -> Result<()> {
        let conf_d = self.data_dir().join("conf.d");
        if !conf_d.is_dir() {
            return Ok(());
        }
        let mut text = String::from("# Written by origin-database-agent.\n");
        if on {
            let path = params::quote(&self.certificate_path().to_string_lossy());
            text.push_str(&format!(
                "ssl = on\nssl_cert_file = {path}\nssl_key_file = {path}\n"
            ));
        } else {
            text.push_str("ssl = off\n");
        }
        files::write_atomic(&conf_d.join("30-tls.conf"), &text)
    }

    fn store_certificate(&self, text: Option<&str>) -> Result<()> {
        let path = self.certificate_path();
        match text {
            Some(text) => {
                let dir = self.tls_dir();
                fs::create_dir_all(&dir)
                    .and_then(|()| fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)))
                    .map_err(Error::io(format!("create {}", dir.display())))?;
                files::sync_dir(&self.settings.data_root)
                    .map_err(Error::io("sync the data root"))?;
                files::write_private(&path, text)?;
            }
            None => remove_if_there(&path)?,
        }
        self.write_tls_configuration(text.is_some())
    }

    /// Puts `certificate` in the place of the one there is, and has a running
    /// engine load it. `true` when a handshake showed that the engine serves it,
    /// `false` when it could not be asked. When the engine does not take it, or
    /// it cannot be put in place, the one before is put back and it is an error.
    pub(super) fn replace_certificate(&mut self, certificate: &Certificate) -> Result<bool> {
        let path = self.certificate_path();
        let before = match fs::read_to_string(&path) {
            Ok(text) => Some(Zeroizing::new(text)),
            // None, or one that is not even text: nothing to put back.
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => None,
            // There is one, and it could not be restored: it is not touched.
            Err(e) => return Err(Error::io(format!("read {}", path.display()))(e)),
        };
        let loaded = self.load_certificate(certificate);
        match loaded {
            Ok(true) => remove_if_there(&self.set_aside_path())
                .unwrap_or_else(|e| log::info(&e.to_string())),
            Ok(false) => {}
            Err(_) => {
                if let Err(e) = self.restore_certificate(before.as_ref().map(|b| b.as_str())) {
                    log::info(&format!("the certificate before is not put back: {e}"));
                }
            }
        }
        loaded
    }

    /// As `replace_certificate`, without the way back.
    fn load_certificate(&mut self, certificate: &Certificate) -> Result<bool> {
        self.store_certificate(Some(certificate.text()))?;
        if !self.postmaster_runs()? {
            return Ok(false);
        }
        self.reload_engine()?;
        let deadline = Instant::now() + LOAD_TIMEOUT;
        loop {
            let served = self.serves(certificate);
            if served == Some(true) {
                return Ok(true);
            }
            if Instant::now() >= deadline || self.interrupt.load(Ordering::SeqCst) {
                if served.is_none() {
                    return Ok(false);
                }
                return Err(Error::Engine(
                    "the engine does not serve the new certificate: the one before stays".into(),
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn restore_certificate(&mut self, before: Option<&str>) -> Result<()> {
        let stored = self.store_certificate(before);
        // Also when storing failed half-way: the engine reads what there is.
        if self.postmaster_runs()? {
            self.reload_engine()?;
        }
        stored
    }

    /// Whether the engine serves `certificate`; `None` when it cannot be asked.
    pub(super) fn serves(&self, certificate: &Certificate) -> Option<bool> {
        match certificate::probe(ENGINE, HANDSHAKE_TIMEOUT) {
            Served::Certificate(leaf) => Some(leaf == certificate.leaf()),
            Served::NoTls => Some(false),
            Served::Unknown => None,
        }
    }

    /// For an engine that did not start with a certificate on the volume. When
    /// its log did not blame the certificate, the failure may pass: it is tried
    /// once more as it is. An engine that still does not start is started without
    /// TLS, and another certificate is asked for: a database that is down helps
    /// no one. The pair is removed only when the engine could not load it, and
    /// set aside otherwise.
    pub(super) fn start_without_certificate(&mut self, mut failure: Error) -> Result<()> {
        if self.stored_certificate().is_none() {
            return Err(failure);
        }
        if !self.certificate_refused() {
            log::info(&format!(
                "the engine did not start, it is tried once more: {failure}"
            ));
            match self.start_postgres() {
                Ok(()) => return Ok(()),
                Err(Error::Interrupted) => return Err(Error::Interrupted),
                Err(e) => failure = e,
            }
        }
        let refused = self.certificate_refused();
        self.write_tls_configuration(false)?;
        if let Err(e) = self.start_postgres() {
            // Not the certificate's doing: it stays.
            self.write_tls_configuration(true)?;
            return Err(e);
        }
        if refused {
            log::info(&format!(
                "the engine cannot load the stored certificate, which is removed: {failure}"
            ));
            return self.store_certificate(None);
        }
        let aside = self.set_aside_path();
        log::info(&format!(
            "the engine does not start with the stored certificate, which is moved to {}: {failure}",
            aside.display()
        ));
        fs::rename(self.certificate_path(), &aside)
            .and_then(|()| files::sync_dir(&self.tls_dir()))
            .map_err(Error::io("set the certificate aside"))
    }

    fn certificate_refused(&self) -> bool {
        self.output
            .as_ref()
            .is_some_and(super::Output::certificate_refused)
    }
}

fn remove_if_there(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(Error::io(format!("remove {}", path.display()))(e))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;
