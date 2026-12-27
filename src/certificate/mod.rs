//! The certificate the engine serves to clients: the key made here, the chain
//! the service signed for it, and the two times the service gave with it.
//!
//! All of it is one file, so that key and chain are replaced together by one
//! rename: two lines with the times, then the PEM blocks. What reads PEM skips
//! the lines, so the engine takes the same file as its certificate and its key.
//! The key never leaves the instance, and `Certificate` does not print it.

mod csr;
mod pem;
mod probe;

pub use csr::Request;
pub use probe::{Served, probe};

use crate::crypto;
use crate::error::{Error, Result};
use crate::time;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use std::time::SystemTime;

const RENEW_AFTER: &str = "renew-after: ";
const EXPIRES_AT: &str = "expires-at: ";

#[derive(Clone, PartialEq, Eq)]
pub struct Certificate {
    /// The whole file.
    text: String,
    /// The server's certificate, DER.
    leaf: Vec<u8>,
    renew_after: SystemTime,
    expires_at: String,
}

impl Certificate {
    /// Checks that `chain` is certificates in PEM, the first of them for `key`,
    /// and keeps nothing of it but those.
    pub fn new(key: &str, chain: &str, renew_after: &str, expires_at: &str) -> Result<Self> {
        let bad = |what: &str| Error::Invalid(format!("the certificate is not usable: {what}"));
        let certificates: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(chain.as_bytes())
                .collect::<std::result::Result<_, _>>()
                .map_err(|_| bad("its chain is not PEM"))?;
        let leaf = certificates
            .first()
            .ok_or_else(|| bad("it has no certificate"))?
            .to_vec();
        let private = PrivateKeyDer::from_pem_slice(key.as_bytes())
            .map_err(|_| bad("its key cannot be read"))?;
        CertifiedKey::from_der(certificates.clone(), private, &crypto::provider()?)
            .map_err(|_| bad("its first certificate is not for its key"))?;
        let renews = time::parse_utc(renew_after).ok_or_else(|| bad("renew_after is no time"))?;
        time::parse_utc(expires_at).ok_or_else(|| bad("expires_at is no time"))?;

        let mut text = format!("{RENEW_AFTER}{renew_after}\n{EXPIRES_AT}{expires_at}\n{key}");
        for certificate in &certificates {
            text.push_str(&pem::encode("CERTIFICATE", certificate));
        }
        Ok(Self {
            text,
            leaf,
            renew_after: renews,
            expires_at: expires_at.to_owned(),
        })
    }

    /// Reads what `text` gave.
    pub fn parse(text: &str) -> Result<Self> {
        let line = |name: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(name))
                .unwrap_or_default()
        };
        const END: &str = "-----END PRIVATE KEY-----\n";
        let key = text
            .find("-----BEGIN PRIVATE KEY-----")
            .zip(text.find(END))
            .and_then(|(from, to)| text.get(from..to + END.len()))
            .unwrap_or_default();
        Self::new(key, text, line(RENEW_AFTER), line(EXPIRES_AT))
    }

    /// The file's content: it holds the key.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn leaf(&self) -> &[u8] {
        &self.leaf
    }

    /// From when the next one is asked for.
    pub fn renew_after(&self) -> SystemTime {
        self.renew_after
    }

    /// As the service wrote it.
    pub fn expires_at(&self) -> &str {
        &self.expires_at
    }
}

impl std::fmt::Debug for Certificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Certificate")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RENEW: &str = "2027-01-16T09:30:00Z";
    const EXPIRES: &str = "2027-01-26T09:30:00Z";

    fn signed() -> (String, String) {
        let signed = rcgen::generate_simple_self_signed(vec!["db.example".into()]).unwrap();
        (signed.signing_key.serialize_pem(), signed.cert.pem())
    }

    #[test]
    fn a_stored_certificate_is_read_back() {
        let (key, chain) = signed();
        let made = Certificate::new(&key, &chain, RENEW, EXPIRES).unwrap();
        assert!(Certificate::parse(made.text()).unwrap() == made);
        assert_eq!(made.expires_at(), EXPIRES);
        assert!(!format!("{made:?}").contains("PRIVATE"));
    }

    #[test]
    fn a_chain_for_another_key_is_refused() {
        let (key, _) = signed();
        let (_, chain) = signed();
        let e = Certificate::new(&key, &chain, RENEW, EXPIRES).unwrap_err();
        assert!(e.to_string().contains("not for its key"), "{e}");
    }

    #[test]
    fn what_is_no_certificate_is_refused() {
        let (key, chain) = signed();
        for (chain, renew) in [("", RENEW), ("junk", RENEW), (chain.as_str(), "soon")] {
            assert!(Certificate::new(&key, chain, renew, EXPIRES).is_err());
        }
        assert!(Certificate::parse("").is_err());
        assert!(Certificate::parse(&key).is_err());
    }

    /// Only certificates are kept of the service's chain.
    #[test]
    fn nothing_but_certificates_is_kept_of_the_chain() {
        let (key, chain) = signed();
        let (other, _) = signed();
        let made =
            Certificate::new(&key, &format!("{other}text\n{chain}"), RENEW, EXPIRES).unwrap();
        assert_eq!(made.text().matches("BEGIN PRIVATE KEY").count(), 1);
        assert!(!made.text().contains("text\n"));
    }
}
