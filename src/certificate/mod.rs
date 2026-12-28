//! The certificate the engine serves to clients: the key made here, the chain
//! the service signed for it, and from when the next one is asked for. That and
//! the expiry follow the certificate's own validity, whatever the service says.
//!
//! All of it is one file, so that key and chain are replaced together by one
//! rename: a line with the time of renewal, then the PEM blocks. What reads PEM
//! skips the line, so the engine takes the same file as its certificate and its
//! key. The key never leaves the instance, `Certificate` does not print it, and
//! the agent's copies of it are wiped when they are dropped.

mod csr;
mod pem;
mod probe;
mod validity;

pub use csr::Request;
pub use probe::{Served, probe};

use crate::crypto;
use crate::error::{Error, Result};
use crate::time;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use std::time::{Duration, SystemTime};
use zeroize::Zeroizing;

/// The soonest the next certificate is asked for after one was issued.
pub const MIN_RENEW_DELAY: Duration = Duration::from_secs(5 * 60);
/// How long before its expiry a certificate is renewed at the latest.
pub const RENEW_MARGIN: Duration = Duration::from_secs(24 * 60 * 60);
/// How far ahead of the instance's clock an issued certificate may start.
pub const CLOCK_SKEW: Duration = Duration::from_secs(5 * 60);

const RENEW_AFTER: &str = "renew-after: ";

fn bad(what: &str) -> Error {
    Error::Invalid(format!("the certificate is not usable: {what}"))
}

#[derive(PartialEq, Eq)]
pub struct Certificate {
    /// The whole file.
    text: Zeroizing<String>,
    /// The server's certificate, DER.
    leaf: Vec<u8>,
    renew_after: SystemTime,
    /// The leaf's `notAfter`.
    expires_at: String,
}

/// What a key and a chain hold, once checked.
struct Checked {
    certificates: Vec<CertificateDer<'static>>,
    not_before: SystemTime,
    not_after: SystemTime,
}

impl Checked {
    /// `chain` is certificates in PEM, the first of them for `key`.
    fn new(key: &str, chain: &str) -> Result<Self> {
        let certificates: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(chain.as_bytes())
                .collect::<std::result::Result<_, _>>()
                .map_err(|_| bad("its chain is not PEM"))?;
        let leaf = certificates
            .first()
            .ok_or_else(|| bad("it has no certificate"))?;
        let (not_before, not_after) =
            validity::of(leaf).ok_or_else(|| bad("its validity cannot be read"))?;
        let private = PrivateKeyDer::from_pem_slice(key.as_bytes())
            .map_err(|_| bad("its key cannot be read"))?;
        CertifiedKey::from_der(certificates.clone(), private, &crypto::provider()?)
            .map_err(|_| bad("its first certificate is not for its key"))?;
        Ok(Self {
            certificates,
            not_before,
            not_after,
        })
    }

    /// The latest time to ask for the next one.
    fn renew_by(&self) -> SystemTime {
        self.not_after
            .checked_sub(RENEW_MARGIN)
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }
}

fn read_renew_after(text: &str) -> Result<SystemTime> {
    time::parse_utc(text).ok_or_else(|| bad("renew_after is no time"))
}

impl Certificate {
    /// A certificate the service just signed. It must be valid at `now`, give or
    /// take the clock's skew. `renew_after` is kept between `MIN_RENEW_DELAY`
    /// from `now` and `RENEW_MARGIN` before the expiry; where the two cross, the
    /// delay wins, so that a short-lived one is not asked for without a pause.
    pub fn issued(key: &str, chain: &str, renew_after: &str, now: SystemTime) -> Result<Self> {
        let checked = Checked::new(key, chain)?;
        if checked.not_before > now + CLOCK_SKEW {
            return Err(bad("it is not valid yet"));
        }
        if checked.not_after <= now {
            return Err(bad("it has expired"));
        }
        let renew_after = read_renew_after(renew_after)?
            .min(checked.renew_by())
            .max(now + MIN_RENEW_DELAY);
        Ok(Self::assemble(key, checked, renew_after))
    }

    /// A certificate as it is, also an expired one, renewed from `renew_after`
    /// on and at the latest `RENEW_MARGIN` before its expiry.
    pub fn new(key: &str, chain: &str, renew_after: &str) -> Result<Self> {
        let checked = Checked::new(key, chain)?;
        let renew_after = read_renew_after(renew_after)?.min(checked.renew_by());
        Ok(Self::assemble(key, checked, renew_after))
    }

    fn assemble(key: &str, checked: Checked, renew_after: SystemTime) -> Self {
        let renew = time::format_utc(renew_after);
        let blocks: Vec<String> = checked
            .certificates
            .iter()
            .map(|c| pem::encode("CERTIFICATE", c))
            .collect();
        let length = RENEW_AFTER.len()
            + renew.len()
            + 1
            + key.len()
            + blocks.iter().map(String::len).sum::<usize>();
        // All at once: a string that grows leaves copies of the key behind.
        let mut text = Zeroizing::new(String::with_capacity(length));
        for part in [RENEW_AFTER, &renew, "\n", key] {
            text.push_str(part);
        }
        for block in &blocks {
            text.push_str(block);
        }
        Self {
            text,
            leaf: checked.certificates[0].to_vec(),
            // As the file says it, to the second.
            renew_after: time::parse_utc(&renew).unwrap_or(renew_after),
            expires_at: time::format_utc(checked.not_after),
        }
    }

    /// Reads what `text` gave.
    pub fn parse(text: &str) -> Result<Self> {
        let renew_after = text
            .lines()
            .find_map(|l| l.strip_prefix(RENEW_AFTER))
            .unwrap_or_default();
        const END: &str = "-----END PRIVATE KEY-----\n";
        let key = text
            .find("-----BEGIN PRIVATE KEY-----")
            .zip(text.find(END))
            .and_then(|(from, to)| text.get(from..to + END.len()))
            .unwrap_or_default();
        Self::new(key, text, renew_after)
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

    /// The leaf's `notAfter`, RFC 3339 in UTC.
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
    use rcgen::{CertificateParams, KeyPair};

    const RENEW: &str = "2027-01-16T09:30:00Z";
    const HOUR: Duration = Duration::from_secs(3600);
    const DAY: Duration = Duration::from_secs(24 * 3600);

    fn at(text: &str) -> SystemTime {
        time::parse_utc(text).unwrap()
    }

    fn now() -> SystemTime {
        at("2027-01-01T00:00:00Z")
    }

    /// A key and its certificate, valid from `not_before` to `not_after`.
    fn valid(not_before: SystemTime, not_after: SystemTime) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["db.example".into()]).unwrap();
        params.not_before = not_before.into();
        params.not_after = not_after.into();
        let certificate = params.self_signed(&key).unwrap();
        (key.serialize_pem(), certificate.pem())
    }

    fn signed() -> (String, String) {
        valid(now() - DAY, now() + 30 * DAY)
    }

    fn issued(renew_after: SystemTime) -> Certificate {
        let (key, chain) = signed();
        Certificate::issued(&key, &chain, &time::format_utc(renew_after), now()).unwrap()
    }

    #[test]
    fn a_stored_certificate_is_read_back() {
        let (key, chain) = signed();
        let made = Certificate::issued(&key, &chain, RENEW, now()).unwrap();
        assert!(Certificate::parse(made.text()).unwrap() == made);
        assert_eq!(made.renew_after(), at(RENEW));
        assert!(!format!("{made:?}").contains("PRIVATE"));
    }

    #[test]
    fn renew_after_in_the_past_is_clamped_up() {
        let certificate = issued(now() - 100 * DAY);
        assert_eq!(certificate.renew_after(), now() + MIN_RENEW_DELAY);
    }

    #[test]
    fn renew_after_past_not_after_is_clamped_down() {
        let certificate = issued(now() + 1000 * DAY);
        assert_eq!(certificate.renew_after(), now() + 30 * DAY - RENEW_MARGIN);
    }

    #[test]
    fn a_short_lived_certificate_is_not_asked_for_without_a_pause() {
        let (key, chain) = valid(now() - HOUR, now() + HOUR);
        let made = Certificate::issued(&key, &chain, RENEW, now()).unwrap();
        assert_eq!(made.renew_after(), now() + MIN_RENEW_DELAY);
    }

    #[test]
    fn the_expiry_is_the_certificates() {
        assert_eq!(
            issued(now() + DAY).expires_at(),
            time::format_utc(now() + 30 * DAY)
        );
    }

    #[test]
    fn an_expired_certificate_is_refused_and_a_stored_one_is_kept() {
        let (key, chain) = valid(now() - 30 * DAY, now());
        let e = Certificate::issued(&key, &chain, RENEW, now()).unwrap_err();
        assert!(e.to_string().contains("has expired"), "{e}");
        assert!(Certificate::new(&key, &chain, RENEW).is_ok());
    }

    #[test]
    fn a_certificate_from_the_future_is_refused_beyond_the_skew() {
        let (key, chain) = valid(now() + CLOCK_SKEW, now() + DAY);
        assert!(Certificate::issued(&key, &chain, RENEW, now()).is_ok());
        let e = Certificate::issued(&key, &chain, RENEW, now() - Duration::from_secs(1));
        assert!(e.unwrap_err().to_string().contains("not valid yet"));
    }

    #[test]
    fn a_stored_certificate_near_its_expiry_is_renewed_whatever_its_file_says() {
        let (key, chain) = valid(now() - 30 * DAY, now() + HOUR);
        let text = format!("renew-after: 2099-01-01T00:00:00Z\n{key}{chain}");
        let stored = Certificate::parse(&text).unwrap();
        assert_eq!(stored.renew_after(), now() + HOUR - RENEW_MARGIN);
    }

    #[test]
    fn a_chain_for_another_key_is_refused() {
        let (key, _) = signed();
        let (_, chain) = signed();
        let e = Certificate::new(&key, &chain, RENEW).unwrap_err();
        assert!(e.to_string().contains("not for its key"), "{e}");
    }

    #[test]
    fn what_is_no_certificate_is_refused() {
        let (key, chain) = signed();
        for (chain, renew) in [("", RENEW), ("junk", RENEW), (chain.as_str(), "soon")] {
            assert!(Certificate::new(&key, chain, renew).is_err());
        }
        assert!(Certificate::parse("").is_err());
        assert!(Certificate::parse(&key).is_err());
    }

    /// Only certificates are kept of the service's chain.
    #[test]
    fn nothing_but_certificates_is_kept_of_the_chain() {
        let (key, chain) = signed();
        let (other, _) = signed();
        let made = Certificate::new(&key, &format!("{other}text\n{chain}"), RENEW).unwrap();
        assert_eq!(made.text().matches("BEGIN PRIVATE KEY").count(), 1);
        assert!(!made.text().contains("text\n"));
    }
}
