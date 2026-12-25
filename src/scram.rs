//! The admin password's SCRAM-SHA-256 verifier.
//!
//! The agent receives the verifier, never the password. A `ScramVerifier` can
//! only be made from a well-formed one, has no `Display`, and prints as
//! `ScramVerifier(..)`: it cannot reach a log line by accident.

use crate::error::{Error, Result};
use std::fmt;

const PREFIX: &str = "SCRAM-SHA-256$";

#[derive(Clone, PartialEq, Eq)]
pub struct ScramVerifier(String);

impl ScramVerifier {
    /// `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`, the form
    /// PostgreSQL stores in `pg_authid.rolpassword`.
    pub fn parse(s: &str) -> Result<Self> {
        // The messages name what is wrong, never the value.
        let bad = |what: &str| {
            Error::Invalid(format!(
                "the admin password hash is not a SCRAM-SHA-256 verifier: {what}"
            ))
        };
        let rest = s
            .strip_prefix(PREFIX)
            .ok_or_else(|| bad("it does not start with SCRAM-SHA-256$"))?;
        let (head, keys) = rest
            .split_once('$')
            .ok_or_else(|| bad("it has no second $"))?;
        let (iterations, salt) = head
            .split_once(':')
            .ok_or_else(|| bad("it has no iteration count"))?;
        let (stored, server) = keys
            .split_once(':')
            .ok_or_else(|| bad("it has no server key"))?;

        let iterations: u32 = iterations
            .parse()
            .map_err(|_| bad("the iteration count is not a number"))?;
        if iterations < 4096 {
            return Err(bad("the iteration count is below 4096"));
        }
        let base64 = |t: &str| {
            !t.is_empty()
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        };
        if !base64(salt) {
            return Err(bad("the salt is not base64"));
        }
        // 32 bytes in base64, with padding.
        for key in [stored, server] {
            if key.len() != 44 || !base64(key) {
                return Err(bad("a key is not 32 bytes of base64"));
            }
        }
        Ok(Self(s.to_owned()))
    }

    /// The verifier as the text of an SQL string literal. Its characters are
    /// base64 and `$:`, none of which ends or escapes a literal.
    pub fn sql_literal(&self) -> String {
        format!("'{}'", self.0)
    }
}

impl fmt::Debug for ScramVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ScramVerifier(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The verifier of the password `correct horse`.
    const GOOD: &str = "SCRAM-SHA-256$4096:EBESExQVFhcYGRobHB0eHw==$UOqfZwCbXXDTuCrizoqrtXrFV8iU37kaMGkhq/x3udE=:KzqaZikndhh8ddarwxITa3uAy5NGsw+BHAXRy6TRhpU=";

    #[test]
    fn accepts_a_well_formed_verifier() {
        assert!(ScramVerifier::parse(GOOD).is_ok());
    }

    #[test]
    fn refuses_a_plain_password_and_other_formats() {
        for bad in [
            "correct horse",
            "md5aabbccddeeff00112233445566778899",
            "SCRAM-SHA-256$4096:salt",
            "SCRAM-SHA-256$10:EBESExQVFhcYGRobHB0eHw==$UOqfZwCbXXDTuCrizoqrtXrFV8iU37kaMGkhq/x3udE=:KzqaZikndhh8ddarwxITa3uAy5NGsw+BHAXRy6TRhpU=",
            "SCRAM-SHA-256$4096:c2FsdA==$short:short",
            "SCRAM-SHA-256$4096:EBESExQVFhcYGRobHB0eHw==$UOqfZwCbXXDTuCrizoqrtXrFV8iU37kaMGkhq/x3udE=:KzqaZikndhh8ddarwxITa3uAy5NGsw+BHAXRy6TRhpU='; DROP",
        ] {
            assert!(ScramVerifier::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_and_debug_never_hold_the_value() {
        let v = ScramVerifier::parse(GOOD).unwrap();
        assert!(!format!("{v:?}").contains("SCRAM"));
        let e = ScramVerifier::parse("SCRAM-SHA-256$4096:c2FsdA==$x:y").unwrap_err();
        assert!(!e.to_string().contains("c2FsdA"));
    }
}
