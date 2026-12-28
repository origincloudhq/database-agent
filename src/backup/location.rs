//! Where the database is backed up to. No secret is in it: the credentials are
//! the instance's own, which WAL-G asks the metadata service for.

use crate::error::{Error, Result};
use crate::files;
use crate::settings::Settings;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    /// The S3 endpoint, `https` only.
    pub endpoint: String,
    pub region: String,
    /// This database's alone.
    pub bucket: String,
}

// Not derived: the bucket is not printed.
impl std::fmt::Debug for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Location").finish_non_exhaustive()
    }
}

impl Location {
    /// On the volume, outside the engine's data directory.
    fn path(settings: &Settings) -> PathBuf {
        settings.data_root.join("backup-location.json")
    }

    /// The one kept on the volume. One that cannot be read is an error, never
    /// none: the log would be taken as archived without being it.
    pub fn load(settings: &Settings) -> Result<Option<Self>> {
        let path = Self::path(settings);
        let failed = || format!("read {}", path.display());
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| Error::Config(format!("{}: not a location", failed()))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io(failed())(e)),
        }
    }

    pub(super) fn store(&self, settings: &Settings) -> Result<()> {
        let text = serde_json::to_string(self).expect("plain data");
        files::write_atomic(&Self::path(settings), &text)
    }

    /// Whether it is one WAL-G can be given.
    pub(super) fn is_usable(&self) -> bool {
        let plain = |text: &str, also: &[u8]| {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || also.contains(&b))
        };
        self.endpoint
            .strip_prefix("https://")
            .is_some_and(|host| !host.is_empty() && host.bytes().all(|b| b.is_ascii_graphic()))
            && plain(&self.region, b"-")
            && plain(&self.bucket, b"-.")
            && (3..=63).contains(&self.bucket.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(endpoint: &str, bucket: &str) -> Location {
        Location {
            endpoint: endpoint.into(),
            region: "eu-central1".into(),
            bucket: bucket.into(),
        }
    }

    #[test]
    fn a_location_is_https_and_a_bucket_alone() {
        assert!(location("https://storage.example", "a-backup").is_usable());
        for (endpoint, bucket) in [
            ("http://storage.example", "a-backup"),
            ("https://", "a-backup"),
            ("https://storage.example", "ab"),
            ("https://storage.example", "a-backup/log"),
            ("https://storage.example", ""),
        ] {
            assert!(!location(endpoint, bucket).is_usable());
        }
    }

    #[test]
    fn the_bucket_is_not_printed() {
        let text = format!("{:?}", location("https://storage.example", "secretname"));
        assert!(!text.contains("secretname"), "{text}");
    }
}
