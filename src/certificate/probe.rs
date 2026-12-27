//! Which certificate the engine serves, asked with a TLS handshake: an engine
//! that cannot load a new pair may silently keep the old one.

use crate::crypto;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// PostgreSQL's request for TLS, sent before the handshake.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Served {
    /// The server's certificate, DER.
    Certificate(Vec<u8>),
    /// The server offers no TLS.
    NoTls,
    /// No answer that tells.
    Unknown,
}

/// Connects to a PostgreSQL server, shakes hands and leaves.
pub fn probe(address: SocketAddr, timeout: Duration) -> Served {
    handshake(address, timeout).unwrap_or(Served::Unknown)
}

fn handshake(address: SocketAddr, timeout: Duration) -> Option<Served> {
    let provider = Arc::new(crypto::provider().ok()?);
    let algorithms = provider.signature_verification_algorithms;
    let mut stream = TcpStream::connect_timeout(&address, timeout).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    stream.write_all(&SSL_REQUEST).ok()?;
    let mut answer = [0];
    stream.read_exact(&mut answer).ok()?;
    match answer[0] {
        b'S' => {}
        b'N' => return Some(Served::NoTls),
        _ => return None,
    }

    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(algorithms)))
        .with_no_client_auth();
    let name = ServerName::IpAddress(address.ip().into());
    let mut tls = ClientConnection::new(Arc::new(config), name).ok()?;
    while tls.is_handshaking() {
        tls.complete_io(&mut stream).ok()?;
    }
    let leaf = tls.peer_certificates()?.first()?.to_vec();

    // A clean end, so that the server has nothing to log.
    tls.send_close_notify();
    while tls.wants_write() {
        tls.write_tls(&mut stream).ok()?;
    }
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.read_to_end(&mut Vec::new());
    Some(Served::Certificate(leaf))
}

/// Takes any certificate: the caller compares it with the one it expects. The
/// signature of the handshake is still checked, so the server has its key.
#[derive(Debug)]
struct AnyCertificate(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, signature, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}
