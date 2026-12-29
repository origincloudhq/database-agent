//! Tests against the real engine: the agent runs as process 1 in a container
//! of the image under test, as it does on the container OS, and the tests
//! drive it with `docker`.
//!
//! `ORIGIN_DB_TEST_IMAGE` names the image. To try a changed agent without
//! building the image again, give `ORIGIN_DB_TEST_AGENT_BIN` (the musl binary)
//! and `ORIGIN_DB_TEST_MAJOR`: the binary is mounted into a container of an
//! engine image of ours, which has the libraries the agent loads. `ORIGIN_DB_TEST_VOLUME_DIR` puts the
//! volumes in a directory of the host (a tmpfs one is fast) instead of Docker volumes.
#![allow(dead_code)]

#[path = "../authority/mod.rs"]
pub mod authority;

use authority::Authority;
use origin_database_agent::certificate::Certificate;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The SCRAM-SHA-256 verifier of the password `correct horse`.
pub const HASH_A: &str = "SCRAM-SHA-256$4096:EBESExQVFhcYGRobHB0eHw==$UOqfZwCbXXDTuCrizoqrtXrFV8iU37kaMGkhq/x3udE=:KzqaZikndhh8ddarwxITa3uAy5NGsw+BHAXRy6TRhpU=";
pub const PASSWORD_A: &str = "correct horse";
/// The verifier of `battery staple`.
pub const HASH_B: &str = "SCRAM-SHA-256$4096:KCkqKywtLi8wMTIzNDU2Nw==$U5YmtwjMlIT6kpB3HiA/sYInx8s+zNXERAE5KSw9CDc=:YTxB4PwVoHfQcX9qXkCwp5OddAfTcmP0Q7oNaqrGyxU=";
pub const PASSWORD_B: &str = "battery staple";

/// The steps the agent marks in its log, in the order it takes them.
pub const STEPS: &[&str] = &[
    "prepare",
    "initdb",
    "commit",
    "configure",
    "start",
    "ready",
    "extensions",
    "admin",
];

static COUNTER: AtomicU32 = AtomicU32::new(0);

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn docker(args: &[&str]) -> Output {
    docker_stdin(args, None)
}

pub fn docker_stdin(args: &[&str], stdin: Option<&str>) -> Output {
    use std::io::Write;
    let mut child = Command::new("docker")
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("docker is needed for these tests");
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(text.as_bytes()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    Output {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

pub fn image() -> String {
    std::env::var("ORIGIN_DB_TEST_IMAGE").expect("ORIGIN_DB_TEST_IMAGE names the image under test")
}

pub fn major() -> u32 {
    if let Ok(m) = std::env::var("ORIGIN_DB_TEST_MAJOR") {
        return m.parse().expect("ORIGIN_DB_TEST_MAJOR is a number");
    }
    // The image knows its own version.
    let out = docker(&[
        "run",
        "--rm",
        "--entrypoint",
        "printenv",
        &image(),
        "ORIGIN_DB_ENGINE_MAJOR",
    ]);
    out.stdout
        .trim()
        .parse()
        .expect("the image sets ORIGIN_DB_ENGINE_MAJOR")
}

fn agent_bin() -> Option<String> {
    std::env::var("ORIGIN_DB_TEST_AGENT_BIN").ok()
}

pub fn agent_path() -> &'static str {
    if agent_bin().is_some() {
        "/agent/origin-database-agent"
    } else {
        "/usr/local/bin/origin-database-agent"
    }
}

/// Where the volume of a container lives.
pub struct Volume {
    spec: String,
    host_dir: Option<PathBuf>,
    /// A volume borrowed from another container is not removed with this one.
    owned: bool,
}

impl Volume {
    pub fn new(name: &str) -> Self {
        match std::env::var("ORIGIN_DB_TEST_VOLUME_DIR") {
            Ok(dir) => {
                let path = PathBuf::from(dir).join(name);
                std::fs::create_dir_all(&path).unwrap();
                Volume {
                    spec: path.display().to_string(),
                    host_dir: Some(path),
                    owned: true,
                }
            }
            Err(_) => Volume {
                spec: name.to_owned(),
                host_dir: None,
                owned: true,
            },
        }
    }

    fn mount(&self) -> String {
        format!("{}:/var/lib/postgresql", self.spec)
    }

    /// Where the agent keeps it, as the agent leaves it.
    fn put_certificate(&self, text: &str) {
        let out = docker_stdin(
            &[
                "run",
                "--rm",
                "-i",
                "--user",
                "0",
                "--entrypoint",
                "sh",
                "-v",
                &self.mount(),
                &image(),
                "-c",
                "cd /var/lib/postgresql && mkdir -m 700 tls && umask 077 && cat > tls/server.pem && chown -R 999:999 tls",
            ],
            Some(text),
        );
        assert!(out.ok, "the certificate was not put: {}", out.stderr);
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        match &self.host_dir {
            // Owned by the container's service user: removed from inside.
            Some(dir) => {
                docker(&[
                    "run",
                    "--rm",
                    "--entrypoint",
                    "rm",
                    "-v",
                    &format!("{}:/v", dir.display()),
                    &image(),
                    "-rf",
                    "/v/",
                ]);
                let _ = std::fs::remove_dir(dir);
            }
            None => {
                docker(&["volume", "rm", "-f", &self.spec]);
            }
        }
    }
}

pub struct Container {
    pub name: String,
    pub volume: Volume,
    config_file: PathBuf,
    /// Another container owns the volume's files and config: do not remove them.
    shares_volume: bool,
}

pub struct Options<'a> {
    /// The agent's configuration file.
    pub config: &'a str,
    /// Extra `-e` variables.
    pub env: &'a [(&'a str, &'a str)],
}

impl Container {
    /// Starts a container of the image: the agent is process 1, `/dev/shm` is 64 MiB as on the container OS.
    /// The volume holds a certificate: without one, no one comes in over the network.
    pub fn run(opts: &Options) -> Container {
        Container::launch(opts, &[], Some(&self_signed()))
    }

    /// As `run`, with `extra` arguments of `docker run` and an empty volume.
    pub fn run_with(opts: &Options, extra: &[String]) -> Container {
        Container::launch(opts, extra, None)
    }

    /// With `certificate` as the file of the certificate on the volume.
    pub fn launch(opts: &Options, extra: &[String], certificate: Option<&str>) -> Container {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let name = format!("odb-test-{}-{n}", std::process::id());
        let config_file = std::env::temp_dir().join(format!("{name}.json"));
        std::fs::write(&config_file, opts.config).unwrap();
        let volume = Volume::new(&format!("{name}-data"));
        if let Some(certificate) = certificate {
            volume.put_certificate(certificate);
        }

        let mut args: Vec<String> = [
            "run",
            "-d",
            "--name",
            &name,
            "--shm-size=64m",
            "-v",
            &volume.mount(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.extend([
            "-v".into(),
            format!(
                "{}:/etc/origin/database-agent.json:ro",
                config_file.display()
            ),
        ]);
        for (k, v) in opts.env {
            args.extend(["-e".into(), format!("{k}={v}")]);
        }
        args.extend_from_slice(extra);
        let mut container = Container {
            name: name.clone(),
            volume,
            config_file: config_file.clone(),
            shares_volume: false,
        };
        container.push_image_args(&mut args);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = docker(&refs);
        assert!(out.ok, "docker run failed: {}", out.stderr);
        container.shares_volume = false;
        container
    }

    /// A new container on this stopped one's volume, whose agent starts after
    /// `script` has run as root. The volume stays this one's.
    pub fn start_after(&self, script: &str) -> Container {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let name = format!("odb-test-{}-{n}", std::process::id());
        let mut args: Vec<String> = [
            "run",
            "-d",
            "--name",
            &name,
            "--shm-size=64m",
            "-v",
            &self.volume.mount(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.extend([
            "-v".into(),
            format!(
                "{}:/etc/origin/database-agent.json:ro",
                self.config_file.display()
            ),
        ]);
        if let Some(bin) = agent_bin() {
            args.extend([
                "-v".into(),
                format!("{bin}:/agent/origin-database-agent:ro"),
                "-e".into(),
                "ORIGIN_DB_ENGINE=postgresql".into(),
                "-e".into(),
                format!("ORIGIN_DB_ENGINE_MAJOR={}", major()),
            ]);
        }
        args.extend([
            "--entrypoint".into(),
            "sh".into(),
            image(),
            "-ec".into(),
            format!("{script}\nexec {} run", agent_path()),
        ]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = docker(&refs);
        assert!(out.ok, "docker run failed: {}", out.stderr);
        Container {
            name,
            volume: Volume {
                spec: self.volume.spec.clone(),
                host_dir: None,
                owned: false,
            },
            config_file: self.config_file.clone(),
            shares_volume: true,
        }
    }

    pub fn config_path(&self) -> &std::path::Path {
        &self.config_file
    }

    /// A new container on this one's volume, started without the pause the first had. Takes the volume over.
    pub fn restart_without_pause(&self) -> Container {
        // The killed container's name and volume stay with it; the replacement mounts the same volume.
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let name = format!("odb-test-{}-{n}", std::process::id());
        let mut args: Vec<String> = [
            "run",
            "-d",
            "--name",
            &name,
            "--shm-size=64m",
            "-v",
            &self.volume.mount(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.extend([
            "-v".into(),
            format!(
                "{}:/etc/origin/database-agent.json:ro",
                self.config_file.display()
            ),
        ]);
        self.push_image_args(&mut args);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = docker(&refs);
        assert!(out.ok, "docker run failed: {}", out.stderr);
        Container {
            name,
            volume: Volume {
                spec: self.volume.spec.clone(),
                host_dir: None,
                owned: false,
            },
            config_file: self.config_file.clone(),
            shares_volume: true,
        }
    }

    fn push_image_args(&self, args: &mut Vec<String>) {
        if let Some(bin) = agent_bin() {
            args.extend([
                "-v".into(),
                format!("{bin}:/agent/origin-database-agent:ro"),
                "-e".into(),
                "ORIGIN_DB_ENGINE=postgresql".into(),
                "-e".into(),
                format!("ORIGIN_DB_ENGINE_MAJOR={}", major()),
                "--entrypoint".into(),
                "/agent/origin-database-agent".into(),
                image(),
                "run".into(),
            ]);
        } else {
            args.push(image());
        }
    }

    /// The identity of the cluster the running engine has, through the engine.
    pub fn system_identifier_while_running(&self) -> Option<String> {
        let out = self.superuser_sql("SELECT system_identifier FROM pg_control_system()");
        out.ok.then(|| out.stdout.trim().to_owned())
    }

    pub fn logs(&self) -> String {
        let out = docker(&["logs", &self.name]);
        format!("{}{}", out.stdout, out.stderr)
    }

    /// How many times the agent has said that the engine runs, over all starts of the container.
    pub fn runs(&self) -> usize {
        self.logs().matches("the engine runs").count()
    }

    pub fn running(&self) -> bool {
        docker(&["inspect", "--format", "{{.State.Running}}", &self.name])
            .stdout
            .trim()
            == "true"
    }

    pub fn exit_code(&self) -> i32 {
        docker(&["inspect", "--format", "{{.State.ExitCode}}", &self.name])
            .stdout
            .trim()
            .parse()
            .unwrap()
    }

    /// Waits until the agent has said `count` times that the engine runs.
    pub fn wait_runs(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(240);
        while Instant::now() < deadline {
            if self.runs() >= count {
                return;
            }
            assert!(
                self.running(),
                "the container stopped; its log:\n{}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
        panic!("the engine did not run in time; the log:\n{}", self.logs());
    }

    /// Waits until the log says the agent is at `step` (it is paused there when ORIGIN_DB_AGENT_PAUSE_AT is set).
    pub fn wait_step(&self, step: &str) {
        let needle = format!("paused at step={step}");
        let deadline = Instant::now() + Duration::from_secs(240);
        while Instant::now() < deadline {
            if self.logs().contains(&needle) {
                return;
            }
            assert!(
                self.running(),
                "the container stopped; its log:\n{}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the agent did not reach {step}; the log:\n{}", self.logs());
    }

    pub fn kill(&self) {
        assert!(docker(&["kill", "-s", "KILL", &self.name]).ok);
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn start(&self) {
        let out = docker(&["start", &self.name]);
        assert!(out.ok, "docker start failed: {}", out.stderr);
    }

    /// `docker stop` with the container OS's grace period. Returns how long it took.
    pub fn stop(&self) -> Duration {
        let t = Instant::now();
        let out = docker(&["stop", "-t", "30", &self.name]);
        assert!(out.ok, "docker stop failed: {}", out.stderr);
        t.elapsed()
    }

    /// The agent's own command, as a person on the instance runs it.
    pub fn agent(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut full = vec!["exec", "-i", &self.name, agent_path()];
        full.extend_from_slice(args);
        docker_stdin(&full, stdin)
    }

    /// SQL as the superuser, over the local socket, as the service user.
    pub fn superuser_sql(&self, sql: &str) -> Output {
        docker_stdin(
            &[
                "exec",
                "-i",
                "-u",
                "postgres",
                &self.name,
                &format!("/usr/lib/postgresql/{}/bin/psql", major()),
                "-X",
                // No command tags: the output is what the queries return.
                "-q",
                "-A",
                "-t",
                "-h",
                "/run/postgresql",
                "-U",
                "postgres",
                "-d",
                "postgres",
                "-v",
                "ON_ERROR_STOP=1",
                "-f",
                "-",
            ],
            Some(sql),
        )
    }

    /// SQL as the customer's admin user, over TCP, with a password.
    pub fn admin_sql(&self, password: &str, sql: &str) -> Output {
        self.sql_as("admin", password, "postgres", sql)
    }

    pub fn sql_as(&self, user: &str, password: &str, database: &str, sql: &str) -> Output {
        let env = format!("PGPASSWORD={password}");
        docker_stdin(
            &[
                "exec",
                "-i",
                "-e",
                &env,
                &self.name,
                &format!("/usr/lib/postgresql/{}/bin/psql", major()),
                "-X",
                "-A",
                "-t",
                "-h",
                "127.0.0.1",
                "-U",
                user,
                "-d",
                database,
                "-v",
                "ON_ERROR_STOP=1",
                "-f",
                "-",
            ],
            Some(sql),
        )
    }

    /// The cluster's identity, read from the volume while no engine runs on it.
    pub fn system_identifier(&self) -> Option<String> {
        let m = major();
        let out = docker(&[
            "run",
            "--rm",
            "--user",
            "999",
            "--entrypoint",
            &format!("/usr/lib/postgresql/{m}/bin/pg_controldata"),
            "-v",
            &self.volume.mount(),
            &image(),
            &format!("/var/lib/postgresql/{m}/data"),
        ]);
        if !out.ok {
            return None;
        }
        out.stdout
            .lines()
            .find_map(|l| l.strip_prefix("Database system identifier:"))
            .map(|v| v.trim().to_owned())
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if std::env::var("ORIGIN_DB_TEST_KEEP").is_ok() {
            return;
        }
        docker(&["rm", "-f", &self.name]);
        if !self.shares_volume {
            let _ = std::fs::remove_file(&self.config_file);
        }
    }
}

/// A certificate file as the agent writes it, of an authority of its own.
pub fn self_signed() -> String {
    let signed = rcgen::generate_simple_self_signed(vec![authority::NAME.into()]).unwrap();
    certificate_file(&signed.signing_key.serialize_pem(), &signed.cert.pem())
}

pub fn certificate_file(key: &str, chain: &str) -> String {
    Certificate::new(key, chain, VALID_UNTIL)
        .unwrap()
        .text()
        .to_owned()
}

/// Far enough for every test.
pub const VALID_UNTIL: &str = "2099-01-01T00:00:00Z";

/// PEM that says it is a certificate and is none: the engine cannot load a chain with it.
pub const NO_CERTIFICATE: &str =
    "-----BEGIN CERTIFICATE-----\nanVuaw==\n-----END CERTIFICATE-----\n";

pub fn config_with(hash: &str, parameters: &str) -> String {
    format!(r#"{{"admin":{{"password_hash":"{hash}"}},"parameters":{parameters}}}"#)
}

/// Python's official image, for the stub of the services.
const STUB_IMAGE: &str =
    "python:3.13-alpine@sha256:2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e";

/// The stub of the metadata and the database service (tests/fixtures/stub.py),
/// on a network of its own, which the agent's container joins.
pub struct Stub {
    name: String,
    dir: PathBuf,
}

impl Stub {
    pub fn start() -> Stub {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let name = format!("odb-stub-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        let signed = rcgen::generate_simple_self_signed(vec!["stub".into()]).unwrap();
        std::fs::write(dir.join("cert.pem"), signed.cert.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), signed.signing_key.serialize_pem()).unwrap();
        std::fs::write(dir.join("stub.py"), include_str!("../fixtures/stub.py")).unwrap();
        std::fs::write(dir.join("s3.py"), include_str!("../fixtures/s3.py")).unwrap();
        let stub = Stub { name, dir };
        let out = docker(&["network", "create", &stub.name]);
        assert!(out.ok, "docker network create failed: {}", out.stderr);
        let mount = format!("{}:/stub:ro", stub.dir.display());
        let out = docker(&[
            "run",
            "-d",
            "--name",
            &stub.name,
            "--network",
            &stub.name,
            "--network-alias",
            "stub",
            "-v",
            &mount,
            STUB_IMAGE,
            "python",
            "/stub/stub.py",
        ]);
        assert!(out.ok, "the stub did not start: {}", out.stderr);
        stub
    }

    /// The `docker run` arguments that let the agent reach and trust the stub.
    pub fn agent_args(&self) -> Vec<String> {
        vec![
            "--network".into(),
            self.name.clone(),
            "-v".into(),
            format!("{}:/stub-ca.pem:ro", self.dir.join("cert.pem").display()),
            "-e".into(),
            "SSL_CERT_FILE=/stub-ca.pem".into(),
        ]
    }

    pub fn desire(&self, desired: &str) {
        let next = self.dir.join("desired.next");
        std::fs::write(&next, desired).unwrap();
        std::fs::rename(next, self.dir.join("desired.json")).unwrap();
    }

    pub fn reports(&self) -> Vec<String> {
        docker(&["logs", &self.name])
            .stdout
            .lines()
            .filter_map(|l| l.strip_prefix("report ").map(str::to_owned))
            .collect()
    }

    /// Waits for a report, after the first `skip`, that holds all of `parts`.
    pub fn wait_report(&self, skip: usize, parts: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(90);
        while !self
            .reports()
            .iter()
            .skip(skip)
            .any(|r| parts.iter().all(|p| r.contains(p)))
        {
            assert!(
                Instant::now() < deadline,
                "no report with {parts:?}: {:?}",
                self.reports()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// The bodies of the certificate requests so far.
    pub fn signing_requests(&self) -> Vec<String> {
        docker(&["logs", &self.name])
            .stdout
            .lines()
            .filter_map(|l| l.strip_prefix("csr ").map(str::to_owned))
            .collect()
    }

    /// Waits for the certificate request after the first `skip`, and answers it
    /// with what `answer` makes of its body.
    pub fn certify(&self, skip: usize, answer: impl Fn(&[u8]) -> String) {
        let deadline = Instant::now() + Duration::from_secs(180);
        let body = loop {
            if let Some(body) = self.signing_requests().get(skip) {
                break body.clone();
            }
            assert!(Instant::now() < deadline, "no certificate request {skip}");
            std::thread::sleep(Duration::from_millis(100));
        };
        let next = self.dir.join("certificate.next");
        std::fs::write(&next, answer(body.as_bytes())).unwrap();
        std::fs::rename(next, self.dir.join(format!("certificate-{skip}.json"))).unwrap();
    }

    /// Answers the request with a certificate of `authority` that is not renewed soon.
    pub fn certify_by(&self, skip: usize, authority: &Authority) {
        self.certify(skip, |body| {
            authority.answer(body, VALID_UNTIL, VALID_UNTIL)
        });
    }

    /// Runs a Python `script` next to the stub, on the agent's network.
    pub fn python(&self, script: &str, args: &[&str]) -> Output {
        let mut full = vec!["exec", &self.name, "python", "-c", script];
        full.extend_from_slice(args);
        docker(&full)
    }

    /// What object storage does from now on: `refuse`, `hang`, or `` to work.
    pub fn storage(&self, mode: &str) {
        let out = self.python(
            "import sys; open('/tmp/s3-mode', 'w').write(sys.argv[1])",
            &[mode],
        );
        assert!(out.ok, "{}", out.stderr);
    }

    /// The requests object storage has had, as `<method> <path> <status>`.
    pub fn storage_requests(&self) -> Vec<String> {
        docker(&["logs", &self.name])
            .stdout
            .lines()
            .filter_map(|l| l.strip_prefix("s3 ").map(str::to_owned))
            .collect()
    }

    /// The uploads `hang-put` has held, as paths.
    pub fn held_uploads(&self) -> Vec<String> {
        docker(&["logs", &self.name])
            .stdout
            .lines()
            .filter_map(|l| l.strip_prefix("s3-hung ").map(str::to_owned))
            .collect()
    }

    /// The service goes away.
    pub fn stop(&self) {
        docker(&["stop", "-t", "1", &self.name]);
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        if std::env::var("ORIGIN_DB_TEST_KEEP").is_ok() {
            return;
        }
        docker(&["rm", "-f", &self.name]);
        docker(&["network", "rm", &self.name]);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
