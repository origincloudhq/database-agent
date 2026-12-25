//! What an engine image holds. Needs Docker and the built image:
//! `ORIGIN_DB_TEST_IMAGE=<image> cargo test --test image -- --ignored`.

mod common;

use common::*;
use std::collections::BTreeSet;

fn allowlist() -> BTreeSet<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("images/extensions.allowlist");
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[test]
#[ignore = "needs Docker and the built image"]
fn only_the_allowlisted_extensions_are_installed() {
    let c = Container::run(&Options {
        config: &config_with(HASH_A, "{}"),
        env: &[],
    });
    c.wait_runs(1);
    let out = c.superuser_sql("SELECT name || ' ' || (SELECT bool_and(trusted) FROM pg_available_extension_versions v WHERE v.name = e.name) FROM pg_available_extensions e ORDER BY name");
    assert!(out.ok, "{}", out.stderr);
    let allowed = allowlist();
    let mut found = BTreeSet::new();
    // Not trusted: the extensions of the allowlist that need a superuser.
    let needs_superuser = |n: &str| {
        n == "pg_stat_statements"
            || n == "vector"
            || n.starts_with("postgis")
            || n.starts_with("address_standardizer")
    };
    for line in out.stdout.lines() {
        let (name, trusted) = line.split_once(' ').unwrap();
        assert!(
            allowed.contains(name),
            "{name} is installed and is not in images/extensions.allowlist"
        );
        assert!(
            trusted == "true" || needs_superuser(name),
            "{name} needs a superuser, so it is not an extension a customer can create"
        );
        found.insert(name.to_owned());
    }
    for must in [
        "plpgsql",
        "pg_stat_statements",
        "pg_trgm",
        "pgcrypto",
        "vector",
        "postgis",
    ] {
        assert!(found.contains(must), "{must} is not installed");
    }
}

#[test]
#[ignore = "needs Docker and the built image"]
fn the_parameter_allowlist_names_the_engines_parameters() {
    let major = major();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("images/parameters-{major}.json"));
    let ours = std::fs::read_to_string(path).unwrap();
    let c = Container::run(&Options {
        config: &config_with(HASH_A, "{}"),
        env: &[],
    });
    c.wait_runs(1);
    let shipped = docker(&[
        "exec",
        &c.name,
        "cat",
        &format!("/usr/share/origin-database-agent/parameters-{major}.json"),
    ]);
    assert!(shipped.ok, "{}", shipped.stderr);
    assert_eq!(shipped.stdout, ours);

    let out = c.superuser_sql("SELECT name || ' ' || context FROM pg_settings");
    assert!(out.ok, "{}", out.stderr);
    let engine: std::collections::BTreeMap<_, _> = out
        .stdout
        .lines()
        .filter_map(|l| l.split_once(' '))
        .collect();
    let list: serde_json::Value = serde_json::from_str(&ours).unwrap();
    for (name, context) in list["parameters"].as_object().unwrap() {
        assert_eq!(
            engine.get(name.as_str()).copied(),
            context.as_str(),
            "{name}"
        );
    }
}

#[test]
#[ignore = "needs Docker and the built image"]
fn pgvector_and_postgis_work() {
    let c = Container::run(&Options {
        config: &config_with(HASH_A, "{}"),
        env: &[],
    });
    c.wait_runs(1);
    let out = c.superuser_sql(
        "CREATE EXTENSION vector; CREATE EXTENSION postgis; \
         SELECT '[1,2,3]'::vector <-> '[1,2,4]'::vector; \
         SELECT ST_AsText(ST_Point(1, 2))",
    );
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(out.stdout.lines().collect::<Vec<_>>(), ["1", "POINT(1 2)"]);
}

#[test]
#[ignore = "needs Docker and the built image"]
fn the_image_has_the_agent_and_wal_g_and_few_layers() {
    let image = image();
    let walg = docker(&["run", "--rm", "--entrypoint", "wal-g", &image, "--version"]);
    assert!(walg.ok, "{}", walg.stderr);
    assert!(walg.stdout.contains("wal-g"), "{}", walg.stdout);
    let agent = docker(&["run", "--rm", &image, "version"]);
    assert!(
        agent.ok && agent.stdout.starts_with("origin-database-agent "),
        "{}",
        agent.stderr
    );
    // The container OS needs container-supervisor 0.2.1 or later for more than three.
    let layers = docker(&[
        "image",
        "inspect",
        "--format",
        "{{len .RootFS.Layers}}",
        &image,
    ]);
    let n: u32 = layers.stdout.trim().parse().unwrap();
    assert!(n <= 3, "{n} layers");
    let env = docker(&[
        "image",
        "inspect",
        "--format",
        "{{json .Config.Env}}",
        &image,
    ]);
    assert!(
        env.stdout.contains("ORIGIN_DB_ENGINE=postgresql"),
        "{}",
        env.stdout
    );
}

/// Waits for what the start-up check of the backup location said.
fn backup_check(config: &str) -> (Container, String) {
    let c = Container::run(&Options { config, env: &[] });
    c.wait_runs(1);
    let line = c
        .logs()
        .lines()
        .find(|l| l.contains("backup location"))
        .expect("the check says how it went")
        .to_owned();
    (c, line)
}

#[test]
#[ignore = "needs Docker and the built image"]
fn the_start_up_check_uploads_to_the_backup_location() {
    let (c, line) = backup_check(r#"{"backup":{"location":"/tmp"}}"#);
    assert!(line.contains("takes uploads"), "{}", c.logs());
    let uploaded = docker(&[
        "exec",
        &c.name,
        "cat",
        "/tmp/origin-database-agent/start-up-check",
    ]);
    assert!(uploaded.ok, "{}", uploaded.stderr);
}

/// A real S3 endpoint with a publicly trusted certificate, and keys it does not
/// know: its refusal shows that WAL-G verified the certificate and got through.
/// Without the image's CA bundle WAL-G retries the handshake until the timeout.
#[test]
#[ignore = "needs Docker, the built image and the internet"]
fn wal_g_reaches_a_publicly_trusted_tls_endpoint() {
    let (c, line) = backup_check(
        r#"{"backup":{"location":"s3://origin-database-agent-tls-check/ci","environment":{"AWS_REGION":"us-east-1","AWS_ACCESS_KEY_ID":"no-such-key-id","AWS_SECRET_ACCESS_KEY":"no-such-secret-key"}}}"#,
    );
    assert!(
        ["403", "InvalidAccessKeyId", "AccessDenied"]
            .iter()
            .any(|answer| line.contains(answer)),
        "no answer from the endpoint:\n{}",
        c.logs()
    );
    assert!(!c.logs().contains("no-such-secret-key"));
}
