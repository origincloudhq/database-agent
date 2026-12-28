//! The validity of a certificate, read from its DER. rustls has read the whole
//! certificate before, so this walks to the two times and reads nothing else.

use crate::time;
use std::time::SystemTime;

const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
/// `[0]`, which holds the version; version 1 leaves it out.
const VERSION: u8 = 0xa0;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;

/// `notBefore` and `notAfter` of the certificate in DER.
pub fn of(certificate: &[u8]) -> Option<(SystemTime, SystemTime)> {
    let (certificate, _) = value(certificate, SEQUENCE)?;
    let (mut rest, _) = value(certificate, SEQUENCE)?;
    if rest.first() == Some(&VERSION) {
        rest = value(rest, VERSION)?.1;
    }
    // The serial number, the signature's algorithm and the issuer.
    for tag in [INTEGER, SEQUENCE, SEQUENCE] {
        rest = value(rest, tag)?.1;
    }
    let (validity, _) = value(rest, SEQUENCE)?;
    let (not_before, rest) = read_time(validity)?;
    let (not_after, _) = read_time(rest)?;
    Some((not_before, not_after))
}

/// The content of the value of `tag` that `der` starts with, and what follows it.
fn value(der: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&found, rest) = der.split_first()?;
    let (&first, mut rest) = rest.split_first()?;
    if found != tag {
        return None;
    }
    let mut length = usize::from(first);
    if first >= 0x80 {
        let bytes = usize::from(first & 0x7f);
        if !(1..=3).contains(&bytes) {
            return None;
        }
        let (digits, after) = rest.split_at_checked(bytes)?;
        length = digits.iter().fold(0, |n, &b| n << 8 | usize::from(b));
        rest = after;
    }
    rest.split_at_checked(length)
}

/// A `UTCTime` or `GeneralizedTime` as RFC 5280 writes them: with seconds, in UTC.
fn read_time(der: &[u8]) -> Option<(SystemTime, &[u8])> {
    let tag = *der.first()?;
    let (content, rest) = value(der, tag)?;
    let text = std::str::from_utf8(content).ok()?;
    let digits = text.strip_suffix('Z')?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let century = match (tag, digits.len()) {
        // Two digits of the year: 1950 to 2049.
        (UTC_TIME, 12) if digits < "50" => "20",
        (UTC_TIME, 12) => "19",
        (GENERALIZED_TIME, 14) => "",
        _ => return None,
    };
    let full = format!("{century}{digits}");
    let part = |from: usize, to: usize| &full[from..to];
    let time = time::parse_utc(&format!(
        "{}-{}-{}T{}:{}:{}Z",
        part(0, 4),
        part(4, 6),
        part(6, 8),
        part(8, 10),
        part(10, 12),
        part(12, 14)
    ))?;
    Some((time, rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair, date_time_ymd};

    #[test]
    fn both_forms_of_time_are_read() {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.not_before = date_time_ymd(2026, 3, 1);
        // From 2050 on a certificate writes `GeneralizedTime`.
        params.not_after = date_time_ymd(2051, 4, 2);
        let certificate = params.self_signed(&key).unwrap();
        let at = |text| time::parse_utc(text).unwrap();
        assert_eq!(
            of(certificate.der()),
            Some((at("2026-03-01T00:00:00Z"), at("2051-04-02T00:00:00Z")))
        );
    }

    #[test]
    fn what_is_cut_short_is_not_read() {
        let signed = rcgen::generate_simple_self_signed(vec!["db.example".into()]).unwrap();
        let der = signed.cert.der();
        for length in 0..der.len() {
            assert_eq!(of(&der[..length]), None, "{length}");
        }
        assert!(of(der).is_some());
    }
}
