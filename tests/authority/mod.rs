//! The tests' certificate authority, which signs what the service would: a
//! server certificate with one name, for the key of the signing request.
#![allow(dead_code)]

use origin_database_agent::time::parse_utc;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, CertifiedIssuer,
    DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime};

/// The name the certificates are for.
pub const NAME: &str = "db.example";

pub struct Authority(CertifiedIssuer<'static, KeyPair>);

impl Default for Authority {
    fn default() -> Self {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        // Unlike the server's: a certificate with its issuer's name reads as self-signed.
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "the tests' authority");
        let key = KeyPair::generate().unwrap();
        Authority(CertifiedIssuer::self_signed(params, key).unwrap())
    }
}

impl Authority {
    /// Its certificate, which a client verifies the server's against.
    pub fn certificate(&self) -> String {
        self.0.pem()
    }

    /// The server's certificate for the signing request in PEM, valid until
    /// `not_after`.
    pub fn sign(&self, request: &str, not_after: SystemTime) -> String {
        // Reading it checks the request's signature.
        let request = CertificateSigningRequestParams::from_pem(request).unwrap();
        let mut params = CertificateParams::new(vec![NAME.into()]).unwrap();
        // As the service's: the name is the alternative name, the subject empty.
        params.distinguished_name = DistinguishedName::new();
        params.not_before = (SystemTime::now() - Duration::from_secs(3600)).into();
        params.not_after = not_after.into();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params
            .signed_by(&request.public_key, &self.0)
            .unwrap()
            .pem()
    }

    /// The service's answer to the body of a certificate request, with a
    /// certificate that expires at `expires_at`.
    pub fn answer(&self, body: &[u8], renew_after: &str, expires_at: &str) -> String {
        let body: Value = serde_json::from_slice(body).unwrap();
        let chain = self.sign(
            body["certificate_signing_request"].as_str().unwrap(),
            parse_utc(expires_at).unwrap(),
        );
        answer_with(&chain, renew_after, expires_at)
    }

    pub fn answer_for_another_key(&self, valid_until: &str) -> String {
        let signed = rcgen::generate_simple_self_signed(vec![NAME.into()]).unwrap();
        answer_with(&signed.cert.pem(), valid_until, valid_until)
    }
}

pub fn answer_with(chain: &str, renew_after: &str, expires_at: &str) -> String {
    json!({"certificate_chain": chain, "renew_after": renew_after, "expires_at": expires_at})
        .to_string()
}
