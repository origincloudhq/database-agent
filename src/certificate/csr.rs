//! A new key and the signing request for it: one PKCS#10 request for an ECDSA
//! P-256 key, signed with SHA-256, with an empty subject and no attributes. The
//! service takes the public key from it and nothing else.

use super::pem;
use crate::crypto;
use crate::error::{Error, Result};
use graviola::hashing::Sha256;
use graviola::signing::ecdsa::{P256, SigningKey};
use zeroize::Zeroizing;

const SEQUENCE: u8 = 0x30;
const BIT_STRING: u8 = 0x03;
/// Version 1, which PKCS#10 writes as 0.
const VERSION: &[u8] = &[0x02, 0x01, 0x00];
const EMPTY_SUBJECT: &[u8] = &[SEQUENCE, 0x00];
const NO_ATTRIBUTES: &[u8] = &[0xa0, 0x00];
/// The algorithm `ecdsa-with-SHA256`, 1.2.840.10045.4.3.2.
const ECDSA_WITH_SHA256: &[u8] = &[
    SEQUENCE, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02,
];

pub struct Request {
    /// The private key, PKCS#8 in PEM. It stays on the instance.
    pub key: Zeroizing<String>,
    /// The signing request in PEM, which is what the service gets.
    pub request: String,
}

impl Request {
    pub fn generate() -> Result<Self> {
        crypto::supported()?;
        let failed = |_| Error::Engine("a key and its signing request cannot be made".into());
        let signing = SigningKey::<P256>::generate().map_err(failed)?;
        let mut key = Zeroizing::new([0; 256]);
        let key = signing.to_pkcs8_der(&mut *key).map_err(failed)?;
        let mut public = [0; 128];
        let public = signing.to_spki_der(&mut public).map_err(failed)?;

        let info = tlv(
            SEQUENCE,
            &[VERSION, EMPTY_SUBJECT, public, NO_ATTRIBUTES].concat(),
        );
        let mut signature = [0; 128];
        let signature = signing
            .sign_asn1::<Sha256>(&[&info], &mut signature)
            .map_err(failed)?;
        // No bits of the last byte are unused.
        let signature = tlv(BIT_STRING, &[&[0], signature].concat());
        let request = tlv(
            SEQUENCE,
            &[&info[..], ECDSA_WITH_SHA256, &signature].concat(),
        );
        Ok(Self {
            key: Zeroizing::new(pem::encode("PRIVATE KEY", key)),
            request: pem::encode("CERTIFICATE REQUEST", &request),
        })
    }
}

/// One value of DER: its tag, length and content, of at most 65535 bytes.
fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let length = content.len();
    let mut out = vec![tag];
    match length {
        0..0x80 => out.push(length as u8),
        0x80..0x100 => out.extend([0x81, length as u8]),
        _ => out.extend([0x82, (length >> 8) as u8, length as u8]),
    }
    out.extend_from_slice(content);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, CertificateSigningRequestParams, PublicKeyData};

    #[test]
    fn the_request_is_signed_by_its_key_and_asks_for_nothing_else() {
        let made = Request::generate().unwrap();
        // Reading it checks the signature.
        let read = CertificateSigningRequestParams::from_pem(&made.request).unwrap();
        assert_eq!(
            read.params.distinguished_name,
            rcgen::DistinguishedName::new()
        );
        let empty = CertificateParams::default();
        assert_eq!(read.params.subject_alt_names, empty.subject_alt_names);
        assert_eq!(read.params.key_usages, empty.key_usages);
        assert_eq!(read.params.custom_extensions, empty.custom_extensions);

        let key = rcgen::KeyPair::from_pem(&made.key).unwrap();
        assert_eq!(read.public_key.der_bytes(), key.der_bytes());
        assert!(made.request.len() <= 16 * 1024);
        assert_ne!(Request::generate().unwrap().key, made.key);
    }
}
