//! Against stand-ins for the engine's programs (tests/fixtures/engine).

use super::*;
use crate::engine::Engine;
use crate::instance::Instance;
use crate::settings::Settings;

const TRANSIENT: &str = "could not map anonymous shared memory: Cannot allocate memory";
const UNLOADABLE: &str = r#"could not load server certificate file "server.pem": bad"#;

/// A volume with a cluster, and the engine on it.
struct Volume {
    root: PathBuf,
    engine: PostgresEngine,
}

impl Volume {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("odb-tls-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let data = root.join("18").join("data");
        fs::create_dir_all(data.join("conf.d")).unwrap();
        fs::write(data.join("PG_VERSION"), "18\n").unwrap();
        let settings = Settings {
            engine: "postgresql".into(),
            major: 18,
            bin_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/engine"),
            data_root: root.clone(),
            run_dir: root.clone(),
            service_user: "postgres".into(),
            config_path: root.join("agent.json"),
            stop_grace: Duration::from_secs(1),
            walg: PathBuf::from("wal-g"),
            walg_timeout: Duration::from_secs(1),
            walg_segment_timeout: Duration::from_secs(1),
        };
        let instance = Instance {
            memory_mib: 1024,
            vcpus: 1,
        };
        Self {
            root,
            engine: PostgresEngine::new(settings, instance),
        }
    }

    fn file(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap_or_default()
    }

    /// A start with TLS configured, with these failures in turn.
    fn start(&mut self, failures: &[&str]) -> Result<()> {
        let fail: String = failures.iter().map(|f| format!("{f}\n")).collect();
        fs::write(self.root.join("fail"), fail).unwrap();
        self.engine.write_tls_configuration(true).unwrap();
        match self.engine.start_postgres() {
            Ok(()) => Ok(()),
            Err(e) => self.engine.start_without_certificate(e),
        }
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let _ = self.engine.stop();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn certificate() -> Certificate {
    let signed = rcgen::generate_simple_self_signed(vec!["db.example".into()]).unwrap();
    Certificate::new(
        &signed.signing_key.serialize_pem(),
        &signed.cert.pem(),
        "2027-01-01T00:00:00Z",
    )
    .unwrap()
}

/// The volume with a certificate on it, and that file's content.
fn with_certificate(name: &str) -> (Volume, String) {
    let volume = Volume::new(name);
    let text = certificate().text().to_owned();
    volume.engine.store_certificate(Some(&text)).unwrap();
    (volume, text)
}

#[test]
fn a_transient_failure_keeps_the_certificate_and_tls() {
    let (mut volume, text) = with_certificate("transient");
    volume.start(&[TRANSIENT]).unwrap();
    assert_eq!(volume.file("starts"), "ssl = on\nssl = on\n");
    assert_eq!(volume.file("tls/server.pem"), text);
}

#[test]
fn a_certificate_that_cannot_be_loaded_is_removed() {
    let (mut volume, _) = with_certificate("unloadable");
    volume.start(&[UNLOADABLE]).unwrap();
    assert_eq!(volume.file("starts"), "ssl = on\nssl = off\n");
    assert!(!volume.engine.certificate_path().exists());
    assert!(!volume.engine.set_aside_path().exists());
}

#[test]
fn a_lasting_failure_of_no_named_cause_sets_the_certificate_aside() {
    let (mut volume, text) = with_certificate("aside");
    volume.start(&[TRANSIENT, TRANSIENT]).unwrap();
    assert_eq!(volume.file("starts"), "ssl = on\nssl = on\nssl = off\n");
    assert!(!volume.engine.certificate_path().exists());
    assert_eq!(volume.file("tls/server.pem.bad"), text);
}

#[test]
fn an_engine_that_does_not_start_without_tls_either_keeps_everything() {
    let (mut volume, text) = with_certificate("neither");
    volume.start(&[TRANSIENT; 3]).unwrap_err();
    assert_eq!(volume.file("tls/server.pem"), text);
    assert!(
        volume
            .file("18/data/conf.d/30-tls.conf")
            .contains("ssl = on")
    );
}

#[test]
fn a_failed_reload_puts_the_certificate_before_back_and_is_the_error() {
    let (mut volume, before) = with_certificate("reload");
    fs::write(volume.root.join("reload-fails"), "").unwrap();
    let e = volume
        .engine
        .replace_certificate(&certificate())
        .unwrap_err();
    assert!(e.to_string().contains("pg_ctl reload"), "{e}");
    assert_eq!(volume.file("tls/server.pem"), before);
    // The failed one, and the one of the way back.
    assert_eq!(volume.file("reloads"), "reload\nreload\n");
}

#[test]
fn a_failed_configuration_write_puts_the_certificate_before_back() {
    let (mut volume, before) = with_certificate("configuration");
    let configuration = volume.root.join("18/data/conf.d/30-tls.conf");
    fs::remove_file(&configuration).unwrap();
    // No file can be renamed over a directory.
    fs::create_dir(&configuration).unwrap();
    let e = volume
        .engine
        .replace_certificate(&certificate())
        .unwrap_err();
    assert!(e.to_string().contains("30-tls.conf"), "{e}");
    assert_eq!(volume.file("tls/server.pem"), before);
}

#[test]
fn a_failed_first_certificate_leaves_none_behind() {
    let mut volume = Volume::new("first");
    fs::write(volume.root.join("reload-fails"), "").unwrap();
    volume
        .engine
        .replace_certificate(&certificate())
        .unwrap_err();
    assert!(!volume.engine.certificate_path().exists());
    assert!(
        volume
            .file("18/data/conf.d/30-tls.conf")
            .contains("ssl = off")
    );
}
