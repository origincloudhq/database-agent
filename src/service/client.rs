//! The requests to the service and to the instance's metadata service. No
//! redirect is followed and no proxy from the environment is used, so that a
//! token only reaches the host it is meant for. No error holds a token or a
//! value of a parameter.

use super::api::{DesiredState, Issued, Report, SigningRequest};
use crate::config::ServiceConfig;
use crate::crypto;
use crate::error::{Error, Result};
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use ureq::Agent;
use ureq::tls::{Certificate, RootCerts, TlsConfig};

const AUDIENCE: &str = "origincloud:database-agent";
/// How long a token lives.
const TOKEN_LIFETIME: Duration = Duration::from_secs(300);
/// Of an answer's body, this much is read.
const MAX_ANSWER: u64 = 1024 * 1024;

/// Why a request did not do what it was for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// `401`. The token is dropped; the next request gets a new one.
    Unauthenticated(String),
    /// `429`: wait this long.
    TooManyRequests(Duration),
    /// `503`: wait this long, then back off.
    Unavailable(Duration),
    /// No answer: no token, no connection, or too slow.
    Unreachable(String),
    /// `400` or `413`: the same request is not sent again.
    Refused(String),
    /// An answer the agent cannot read or does not expect.
    Unreadable(String),
}

impl Failure {
    /// Whether another request now would meet the same.
    pub fn ends_the_round(&self) -> bool {
        !matches!(self, Failure::Refused(_) | Failure::Unreadable(_))
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Unauthenticated(m) => write!(f, "the token is not accepted: {m}"),
            Failure::TooManyRequests(d) => {
                write!(f, "too many requests, to wait {}s", d.as_secs())
            }
            Failure::Unavailable(d) => write!(f, "unavailable, to wait {}s", d.as_secs()),
            Failure::Unreachable(m) | Failure::Unreadable(m) => f.write_str(m),
            Failure::Refused(m) => write!(f, "refused: {m}"),
        }
    }
}

struct Answer {
    status: u16,
    retry_after: Option<Duration>,
    body: Vec<u8>,
}

pub struct Client {
    api: Agent,
    metadata: Agent,
    endpoint: String,
    metadata_endpoint: String,
    /// The token and when it was asked for. Only ever in memory.
    token: Option<(String, Instant)>,
    /// A token with less than this left is replaced.
    renew_before: Duration,
}

impl Client {
    /// Trusts the CA certificates of the system. `timeout` covers a whole request.
    pub fn new(config: &ServiceConfig, timeout: Duration) -> Result<Self> {
        let roots: Vec<Certificate<'static>> = rustls_native_certs::load_native_certs()
            .certs
            .iter()
            .map(|c| Certificate::from_der(c.as_ref()).to_owned())
            .collect();
        if roots.is_empty() {
            return Err(Error::Config("the system has no CA certificates".into()));
        }
        Self::with_roots(config, roots, timeout)
    }

    /// Trusts the certificates in `roots`, DER, and nothing else.
    pub fn with_der_roots(
        config: &ServiceConfig,
        roots: &[Vec<u8>],
        timeout: Duration,
    ) -> Result<Self> {
        let roots = roots
            .iter()
            .map(|der| Certificate::from_der(der).to_owned())
            .collect();
        Self::with_roots(config, roots, timeout)
    }

    fn with_roots(
        config: &ServiceConfig,
        roots: Vec<Certificate<'static>>,
        timeout: Duration,
    ) -> Result<Self> {
        let endpoint = base_url(&config.endpoint, &["https://"])
            .ok_or_else(|| Error::Config("service.endpoint is not an https URL".into()))?;
        let metadata_endpoint = base_url(&config.metadata_endpoint, &["http://", "https://"])
            .ok_or_else(|| Error::Config("service.metadata_endpoint is not a URL".into()))?;
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::Specific(Arc::new(roots)))
            .unversioned_rustls_crypto_provider(Arc::new(crypto::provider()?))
            .build();
        let agent = |https_only: bool| {
            Agent::config_builder()
                .tls_config(tls.clone())
                .https_only(https_only)
                .max_redirects(0)
                .max_redirects_will_error(false)
                .http_status_as_error(false)
                .timeout_global(Some(timeout))
                .proxy(None)
                .build()
                .new_agent()
        };
        Ok(Self {
            api: agent(true),
            metadata: agent(false),
            endpoint,
            metadata_endpoint,
            token: None,
            renew_before: Duration::from_secs(60),
        })
    }

    /// For the tests, which cannot wait four minutes for a token's end.
    pub fn renewing_before(mut self, left: Duration) -> Self {
        self.renew_before = left;
        self
    }

    /// `admin_password_version` names the password set since the agent started:
    /// the service then leaves its verifier out.
    pub fn desired_state(
        &mut self,
        admin_password_version: Option<&str>,
    ) -> std::result::Result<DesiredState, Failure> {
        let authorization = self.authorization()?;
        let mut request = self
            .api
            .get(format!("{}/v1/agent/desiredState", self.endpoint))
            .header("Authorization", &authorization);
        if let Some(version) = admin_password_version {
            request = request.query("admin_password_version", version);
        }
        let answer = read(request.call(), "the service")?;
        if answer.status != 200 {
            return Err(self.failure(answer));
        }
        // serde_json's message can quote a value: only the position is kept.
        serde_json::from_slice(&answer.body).map_err(|e| {
            Failure::Unreadable(format!(
                "the desired state cannot be read (line {}, column {})",
                e.line(),
                e.column()
            ))
        })
    }

    pub fn report(&mut self, report: &Report) -> std::result::Result<(), Failure> {
        let authorization = self.authorization()?;
        let body = serde_json::to_vec(report).expect("plain data");
        let answer = read(
            self.api
                .post(format!("{}/v1/agent/reports", self.endpoint))
                .header("Authorization", &authorization)
                .header("Content-Type", "application/json")
                .send(&body[..]),
            "the service",
        )?;
        match answer.status {
            204 => Ok(()),
            _ => Err(self.failure(answer)),
        }
    }

    /// Asks for a certificate for the key that signed `signing_request`.
    pub fn certificate(&mut self, signing_request: &str) -> std::result::Result<Issued, Failure> {
        let authorization = self.authorization()?;
        let body = serde_json::to_vec(&SigningRequest {
            certificate_signing_request: signing_request,
        })
        .expect("plain data");
        let answer = read(
            self.api
                .post(format!("{}/v1/agent/certificates", self.endpoint))
                .header("Authorization", &authorization)
                .header("Content-Type", "application/json")
                .send(&body[..]),
            "the service",
        )?;
        if answer.status != 200 {
            return Err(self.failure(answer));
        }
        serde_json::from_slice(&answer.body).map_err(|e| {
            Failure::Unreadable(format!(
                "the certificate cannot be read (line {}, column {})",
                e.line(),
                e.column()
            ))
        })
    }

    fn failure(&mut self, answer: Answer) -> Failure {
        let wait = answer.retry_after.unwrap_or(Duration::from_secs(1));
        match answer.status {
            401 => {
                self.token = None;
                Failure::Unauthenticated(refusal(&answer))
            }
            429 => Failure::TooManyRequests(wait),
            503 => Failure::Unavailable(wait),
            400 | 413 => Failure::Refused(refusal(&answer)),
            _ => Failure::Unreadable(format!("the service answered {}", refusal(&answer))),
        }
    }

    /// The `Authorization` header's value, with a token that has long enough left.
    fn authorization(&mut self) -> std::result::Result<String, Failure> {
        let fresh = self.token.as_ref().filter(|(_, asked)| {
            TOKEN_LIFETIME.saturating_sub(asked.elapsed()) > self.renew_before
        });
        if let Some((token, _)) = fresh {
            return Ok(format!("Bearer {token}"));
        }
        let asked = Instant::now();
        let ttl = TOKEN_LIFETIME.as_secs().to_string();
        let session = secret(read(
            self.metadata
                .put(format!("{}/latest/api/token", self.metadata_endpoint))
                .header("X-Origincloud-Metadata-Token-TTL-Seconds", &ttl)
                .send_empty(),
            "the metadata service",
        )?)?;
        let token = secret(read(
            self.metadata
                .get(format!(
                    "{}/latest/meta-data/service-account/token?audience={AUDIENCE}",
                    self.metadata_endpoint
                ))
                .header("X-Origincloud-Metadata-Token", &session)
                .call(),
            "the metadata service",
        )?)?;
        let header = format!("Bearer {token}");
        self.token = Some((token, asked));
        Ok(header)
    }
}

/// `url` without its trailing `/`, when it has one of `schemes`, a host, and
/// neither credentials, a query nor a fragment.
fn base_url(url: &str, schemes: &[&str]) -> Option<String> {
    let rest = schemes.iter().find_map(|s| url.strip_prefix(s))?;
    let host = rest.split('/').next()?;
    let plain = !host.is_empty()
        && !url
            .chars()
            .any(|c| matches!(c, '@' | '?' | '#') || c.is_whitespace() || c.is_control());
    plain.then(|| url.trim_end_matches('/').to_owned())
}

fn read(
    response: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    from: &str,
) -> std::result::Result<Answer, Failure> {
    let unreachable = |e: ureq::Error| Failure::Unreachable(format!("{from} did not answer: {e}"));
    let mut response = response.map_err(unreachable)?;
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        // Not for longer than an hour, whatever is asked.
        .map(|s: u64| Duration::from_secs(s.min(3600)));
    Ok(Answer {
        status: response.status().as_u16(),
        retry_after,
        body: response
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER)
            .read_to_vec()
            .map_err(unreachable)?,
    })
}

/// A token as the metadata service answers it: its text.
fn secret(answer: Answer) -> std::result::Result<String, Failure> {
    if answer.status != 200 {
        return Err(Failure::Unreachable(format!(
            "the metadata service answered {}",
            answer.status
        )));
    }
    std::str::from_utf8(&answer.body)
        .ok()
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic()))
        .map(str::to_owned)
        .ok_or_else(|| Failure::Unreachable("the metadata service answered no token".into()))
}

/// The status, and what the refusal says in the service's own form.
fn refusal(answer: &Answer) -> String {
    #[derive(Deserialize)]
    struct Body {
        error: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        code: String,
        #[serde(default)]
        violations: Vec<Violation>,
    }
    #[derive(Deserialize)]
    struct Violation {
        field: String,
        cause: String,
    }
    let mut out = answer.status.to_string();
    if let Ok(body) = serde_json::from_slice::<Body>(&answer.body) {
        out.push(' ');
        out.push_str(&body.error.code);
        for v in body.error.violations.iter().take(5) {
            out.push_str(&format!("; {} {}", v.field, v.cause));
        }
    }
    out.chars().filter(|c| !c.is_control()).take(500).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_https_url_is_an_endpoint() {
        let https = |u| base_url(u, &["https://"]);
        assert_eq!(
            https("https://db.example/x/").as_deref(),
            Some("https://db.example/x")
        );
        for bad in [
            "http://db.example",
            "db.example",
            "https://",
            "https://user:secret@db.example",
            "https://db.example?a=1",
            "https://db.example #",
        ] {
            assert_eq!(https(bad), None, "{bad}");
        }
    }
}
