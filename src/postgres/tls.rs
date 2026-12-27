//! TLS of the engine's network connections: the certificate on the volume,
//! outside the data directory, so that no backup holds its key, and the file of
//! settings that turns TLS on once there is one. `pg_hba.conf` takes no network
//! connection without TLS, so before the first certificate there is none.

use super::PostgresEngine;
use super::{files, params};
use crate::certificate::{self, Certificate, Served};
use crate::error::{Error, Result};
use crate::log;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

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

    /// The certificate on the volume, when there is one the engine can be given.
    pub fn stored_certificate(&self) -> Option<Certificate> {
        let path = self.certificate_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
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
            None => match fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(Error::io(format!("remove {}", path.display()))(e));
                }
                _ => {}
            },
        }
        self.write_tls_configuration(text.is_some())
    }

    /// Puts `certificate` in the place of the one there is, and has a running
    /// engine load it. `true` when a handshake showed that the engine serves it,
    /// `false` when it could not be asked. When the engine does not take it, the
    /// one before is put back and it is an error.
    pub(super) fn replace_certificate(&mut self, certificate: &Certificate) -> Result<bool> {
        let before = fs::read_to_string(self.certificate_path()).ok();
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
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        self.store_certificate(before.as_deref())?;
        self.reload_engine()?;
        Err(Error::Engine(
            "the engine does not serve the new certificate: the one before stays".into(),
        ))
    }

    /// Whether the engine serves `certificate`; `None` when it cannot be asked.
    pub(super) fn serves(&self, certificate: &Certificate) -> Option<bool> {
        match certificate::probe(ENGINE, HANDSHAKE_TIMEOUT) {
            Served::Certificate(leaf) => Some(leaf == certificate.leaf()),
            Served::NoTls => Some(false),
            Served::Unknown => None,
        }
    }

    /// An engine that does not start with the certificate on the volume starts
    /// without it, and another is asked for: a database that is down helps no one.
    pub(super) fn start_without_certificate(&mut self, failure: Error) -> Result<()> {
        if self.stored_certificate().is_none() {
            return Err(failure);
        }
        self.write_tls_configuration(false)?;
        match self.start_postgres() {
            Ok(()) => {
                log::info(&format!(
                    "the engine does not start with the stored certificate, which is removed: {failure}"
                ));
                self.store_certificate(None)
            }
            Err(e) => {
                // Not the certificate's doing: it stays.
                self.write_tls_configuration(true)?;
                Err(e)
            }
        }
    }
}
