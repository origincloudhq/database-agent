//! The agent's configuration: a JSON file. With `service`, the customer's
//! parameters come from the managed database service and `parameters` is not read.
//!
//! ```json
//! {
//!   "instance": { "memory_mib": 4096, "vcpus": 2 },
//!   "admin": { "user": "admin", "password_hash": "SCRAM-SHA-256$..." },
//!   "parameters": { "max_connections": 200, "work_mem": "8MB" },
//!   "backup": { "location": "s3://bucket/prefix", "environment": { "AWS_REGION": "..." } },
//!   "service": { "endpoint": "https://..." }
//! }
//! ```
//!
//! Every field is optional. `instance` overrides what the agent detects.
//! `parameters` is the whole set of the customer's parameters, in the engine's
//! own names.

use crate::error::{Error, Result};
use crate::scram::ScramVerifier;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub instance: InstanceConfig,
    pub admin: Option<AdminConfig>,
    #[serde(default)]
    pub parameters: BTreeMap<String, ParamValue>,
    pub backup: Option<BackupConfig>,
    /// The managed database service. Without it the agent works from this file alone.
    pub service: Option<ServiceConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    /// The service's base URL, `https` only.
    pub endpoint: String,
    /// The instance's metadata service, where the agent gets its token.
    #[serde(default = "default_metadata_endpoint")]
    pub metadata_endpoint: String,
}

fn default_metadata_endpoint() -> String {
    "http://169.254.169.254".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    /// `s3://bucket/prefix`, or the absolute path of a directory.
    pub location: String,
    /// WAL-G's other settings, its credentials among them.
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
}

// Not derived: the credentials must not be printed.
impl std::fmt::Debug for BackupConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupConfig")
            .field("location", &self.location)
            .field("environment", &self.environment.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    pub memory_mib: Option<u64>,
    pub vcpus: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminConfig {
    #[serde(default = "default_admin_user")]
    pub user: String,
    pub password_hash: String,
}

// Not derived: the hash must not be printed.
impl std::fmt::Debug for AdminConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminConfig")
            .field("user", &self.user)
            .field("password_hash", &"..")
            .finish()
    }
}

fn default_admin_user() -> String {
    "admin".to_owned()
}

/// A parameter's value as JSON writes it.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ParamValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

impl ParamValue {
    pub fn to_text(&self) -> String {
        match self {
            ParamValue::Bool(b) => b.to_string(),
            ParamValue::Int(i) => i.to_string(),
            ParamValue::Float(f) => f.to_string(),
            ParamValue::Text(s) => s.clone(),
        }
    }
}

impl Config {
    /// A file that is not there is an empty configuration: the agent then
    /// runs the engine with its defaults.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => {
                Self::parse(&bytes).map_err(|e| Error::Config(format!("{}: {e}", path.display())))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::Config(format!("{}: {e}", path.display()))),
        }
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        // serde_json's message quotes the offending value, which can be the
        // admin's verifier or a credential: report only the kind and position.
        serde_json::from_slice(bytes).map_err(|e| {
            let kind = match e.classify() {
                serde_json::error::Category::Io => "unreadable",
                serde_json::error::Category::Syntax => "not valid JSON",
                serde_json::error::Category::Data => {
                    "a value of the wrong type or an unknown field"
                }
                serde_json::error::Category::Eof => "cut short",
            };
            Error::Config(format!(
                "{kind} at line {}, column {}",
                e.line(),
                e.column()
            ))
        })
    }

    pub fn admin_hash(&self) -> Result<Option<(String, ScramVerifier)>> {
        self.admin
            .as_ref()
            .map(|a| Ok((a.user.clone(), ScramVerifier::parse(&a.password_hash)?)))
            .transpose()
    }

    pub fn parameter_texts(&self) -> BTreeMap<String, String> {
        self.parameters
            .iter()
            .map(|(k, v)| (k.clone(), v.to_text()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_converts_values() {
        let c = Config::parse(br#"{"parameters":{"max_connections":200,"fsync":true,"work_mem":"8MB","random_page_cost":1.1}}"#).unwrap();
        let p = c.parameter_texts();
        assert_eq!(p["max_connections"], "200");
        assert_eq!(p["fsync"], "true");
        assert_eq!(p["work_mem"], "8MB");
        assert_eq!(p["random_page_cost"], "1.1");
    }

    #[test]
    fn a_config_of_the_wrong_shape_is_reported_without_its_values() {
        let secret = "SCRAM-SHA-256$4096:c2VjcmV0c2FsdA==$stored:server";
        for doc in [
            format!(r#"{{"admin":"{secret}"}}"#),
            format!(r#"{{"admin":{{"password_hash":["{secret}"]}}}}"#),
            format!(r#"{{"{secret}":1}}"#),
            format!(r#"{{"admin":{{"password_hash":"{secret}""#),
        ] {
            let e = Config::parse(doc.as_bytes()).unwrap_err().to_string();
            assert!(!e.contains("c2VjcmV0c2FsdA"), "{e}");
            assert!(e.contains("line 1"), "{e}");
        }
    }

    #[test]
    fn refuses_unknown_fields() {
        assert!(Config::parse(br#"{"admin_hash":"x"}"#).is_err());
    }

    #[test]
    fn a_wrong_hash_is_reported_without_it() {
        let c = Config::parse(br#"{"admin":{"password_hash":"hunter2-secret"}}"#).unwrap();
        let e = c.admin_hash().unwrap_err().to_string();
        assert!(!e.contains("hunter2"));
        assert!(!format!("{c:?}").contains("hunter2"));
    }
}
