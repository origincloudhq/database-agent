//! The agent against the real engine. Needs Docker and an image:
//! `ORIGIN_DB_TEST_IMAGE=<image> cargo test --test engine -- --ignored`.
//! See tests/common/mod.rs.

mod common;

use common::authority::{Authority, NAME, answer_with};
use common::*;
use origin_database_agent::time::format_utc;
use serde_json::Value;
use std::time::{Duration, SystemTime};

fn status(c: &Container) -> Value {
    let out = c.agent(&["status"], None);
    assert!(out.ok, "status failed: {}", out.stderr);
    serde_json::from_str(&out.stdout).unwrap()
}

fn started() -> Container {
    let c = Container::run(&Options {
        config: &config_with(HASH_A, r#"{"max_connections":150}"#),
        env: &[],
    });
    c.wait_runs(1);
    c
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn initializes_starts_and_reports_status() {
    let c = started();
    let s = status(&c);
    assert_eq!(s["state"], "running");
    assert_eq!(s["role"], "primary");
    assert_eq!(s["in_sync"], true);
    assert!(
        s["version"]
            .as_str()
            .unwrap()
            .starts_with(&major().to_string()),
        "{s}"
    );
    assert!(!s["version"].as_str().unwrap().contains(' '), "{s}");
    assert!(s["log_position"].as_str().unwrap().contains('/'));

    // The agent's defaults, the customer's parameters over them, and the limit of the container OS.
    let show = |what: &str| {
        c.superuser_sql(&format!("SHOW {what}"))
            .stdout
            .trim()
            .to_owned()
    };
    assert_eq!(show("max_connections"), "150");
    assert_eq!(show("dynamic_shared_memory_type"), "mmap");
    assert_eq!(
        show("shared_preload_libraries"),
        "supautils, pg_stat_statements"
    );
    assert!(!show("shared_buffers").is_empty());

    // The agent is not the superuser's way in for the customer, and it does not run as root.
    let status = docker(&["exec", &c.name, "cat", "/proc/1/status"]);
    assert!(
        status.stdout.contains("\nUid:\t999\t999\t999\t999\n"),
        "the agent runs as the service user: {}",
        status.stdout
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_admin_is_no_superuser_and_the_superuser_is_local_only() {
    let c = started();

    let me = c.admin_sql(PASSWORD_A, "SELECT rolsuper, rolcreaterole, rolcreatedb, rolreplication FROM pg_roles WHERE rolname = current_user");
    assert!(me.ok, "{}", me.stderr);
    assert_eq!(me.stdout.trim(), "f|t|t|f");

    // What the admin may do: roles, logical databases, statistics.
    let work = c.admin_sql(PASSWORD_A, "CREATE ROLE app LOGIN PASSWORD 'x'");
    assert!(work.ok, "{}", work.stderr);
    let db = c.admin_sql(PASSWORD_A, "CREATE DATABASE appdb");
    assert!(db.ok, "{}", db.stderr);
    let stats = c.admin_sql(PASSWORD_A, "SELECT count(*) >= 0 FROM pg_stat_statements");
    assert!(stats.ok, "{}", stats.stderr);
    // And what it may not.
    let denied = c.admin_sql(PASSWORD_A, "ALTER SYSTEM SET max_connections = 5");
    assert!(!denied.ok);
    let denied = c.admin_sql(PASSWORD_A, "CREATE ROLE evil SUPERUSER");
    assert!(!denied.ok);
    // Every new database has pg_stat_statements: the agent made it in template1.
    let ext = c.sql_as(
        "app",
        "x",
        "appdb",
        "SELECT extname FROM pg_extension WHERE extname = 'pg_stat_statements'",
    );
    assert!(ext.ok, "{}", ext.stderr);
    assert_eq!(ext.stdout.trim(), "pg_stat_statements");

    // A wrong password, and the superuser over the network, are refused.
    assert!(!c.admin_sql("wrong", "SELECT 1").ok);
    assert!(!c.sql_as("postgres", "anything", "postgres", "SELECT 1").ok);
    // The superuser over the local socket: the agent's own way.
    assert!(c.superuser_sql("SELECT 1").ok);
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn parameters_are_reloaded_or_wait_for_a_restart_and_say_which() {
    let c = started();

    let out = c.agent(
        &["apply-parameters", "-"],
        Some(r#"{"max_connections":150,"work_mem":"8MB","log_checkpoints":false}"#),
    );
    assert!(out.ok, "{}", out.stderr);
    let outcome: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(
        outcome["reloaded"],
        serde_json::json!(["log_checkpoints", "work_mem"])
    );
    assert_eq!(outcome["restart_required"], serde_json::json!([]));

    let out = c.agent(
        &["apply-parameters", "-"],
        Some(r#"{"max_connections":200,"work_mem":"8MB","log_checkpoints":false}"#),
    );
    assert!(out.ok, "{}", out.stderr);
    let outcome: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(
        outcome["restart_required"],
        serde_json::json!(["max_connections"])
    );
    assert_eq!(outcome["reloaded"], serde_json::json!([]));

    // The change is there when asked, and the running engine did not take it.
    let s = status(&c);
    assert_eq!(s["pending_restart"], serde_json::json!(["max_connections"]));
    assert_eq!(c.superuser_sql("SHOW max_connections").stdout.trim(), "150");
    assert_eq!(c.superuser_sql("SHOW work_mem").stdout.trim(), "8MB");

    // A value or a name the engine refuses, and one that is the agent's: nothing changes.
    for bad in [
        r#"{"work_mem":"zzz"}"#,
        r#"{"no_such_parameter":"1"}"#,
        r#"{"listen_addresses":"127.0.0.1"}"#,
        r#"{"shared_preload_libraries":""}"#,
        r#"{"session_preload_libraries":"nope"}"#,
        r#"{"local_preload_libraries":"nope"}"#,
        r#"{"dynamic_library_path":"/tmp"}"#,
    ] {
        let out = c.agent(&["apply-parameters", "-"], Some(bad));
        assert!(!out.ok, "{bad} was accepted");
    }
    assert_eq!(c.superuser_sql("SHOW work_mem").stdout.trim(), "8MB");
    let out = c.agent(
        &["apply-parameters", "-"],
        Some(r#"{"max_connections":200,"work_mem":"8MB","log_checkpoints":false}"#),
    );
    assert!(
        out.ok,
        "a refused change left the configuration broken: {}",
        out.stderr
    );
    assert_eq!(
        serde_json::from_str::<Value>(&out.stdout).unwrap()["restart_required"],
        serde_json::json!([])
    );

    // The restart takes it up: the agent's configuration file is what starts with it.
    c.stop();
    c.start();
    c.wait_runs(2);
    // The configuration file says 150 again at the start, and replaces the parameters.
    assert_eq!(c.superuser_sql("SHOW max_connections").stdout.trim(), "150");
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_isolation_level_is_reloaded_and_commit_timestamps_wait_for_a_restart() {
    const PARAMETERS: &str = r#"{"max_connections":150,"default_transaction_isolation":"repeatable read","track_commit_timestamp":"on"}"#;
    let c = started();
    let show = |what: &str| {
        c.admin_sql(PASSWORD_A, &format!("SHOW {what}"))
            .stdout
            .trim()
            .to_owned()
    };
    assert_eq!(show("default_transaction_isolation"), "read committed");
    assert_eq!(show("track_commit_timestamp"), "off");

    let out = c.agent(&["apply-parameters", "-"], Some(PARAMETERS));
    assert!(out.ok, "{}", out.stderr);
    let outcome: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(
        outcome["reloaded"],
        serde_json::json!(["default_transaction_isolation"])
    );
    assert_eq!(
        outcome["restart_required"],
        serde_json::json!(["track_commit_timestamp"])
    );
    assert_eq!(show("default_transaction_isolation"), "repeatable read");
    assert_eq!(show("track_commit_timestamp"), "off");

    // A start takes the configuration file's parameters.
    std::fs::write(c.config_path(), config_with(HASH_A, PARAMETERS)).unwrap();
    c.stop();
    c.start();
    c.wait_runs(2);
    assert_eq!(show("default_transaction_isolation"), "repeatable read");
    assert_eq!(show("track_commit_timestamp"), "on");
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn sighup_reads_the_configuration_again() {
    let c = started();
    let cfg = config_with(HASH_A, r#"{"max_connections":150,"work_mem":"7MB"}"#);
    // The file is mounted read-only from the host; the test changes it there.
    std::fs::write(c.config_path(), cfg).unwrap();
    assert!(docker(&["kill", "-s", "HUP", &c.name]).ok);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while c.superuser_sql("SHOW work_mem").stdout.trim() != "7MB" {
        assert!(
            std::time::Instant::now() < deadline,
            "the reload did not happen: {}",
            c.logs()
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_kill_at_any_step_of_the_first_initialization_is_made_good_by_the_next_start() {
    for step in STEPS {
        let c = Container::run(&Options {
            config: &config_with(HASH_A, "{}"),
            env: &[("ORIGIN_DB_AGENT_PAUSE_AT", step)],
        });
        c.wait_step(step);
        c.kill();
        let identity_before = c.system_identifier();
        recover_and_check(&c, step, identity_before);
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_kill_in_the_middle_of_a_step_is_made_good_too() {
    // initdb is running; the engine is starting.
    for (step, wait_ms) in [
        ("initdb", 150u64),
        ("configure", 0),
        ("start", 300),
        ("ready", 20),
    ] {
        let c = Container::run(&Options {
            config: &config_with(HASH_A, "{}"),
            env: &[("ORIGIN_DB_AGENT_PAUSE_AT", "never")],
        });
        // Not paused: the log tells where the agent is, and the kill follows at once.
        let needle = format!("step={step}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(240);
        while !c.logs().contains(&needle) {
            assert!(
                std::time::Instant::now() < deadline && c.running(),
                "{}",
                c.logs()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_millis(wait_ms));
        c.kill();
        let identity_before = c.system_identifier();
        recover_and_check(&c, step, identity_before);
    }
}

/// Starts the killed container again with no pause: it must finish the initialization, and keep a cluster that was complete.
fn recover_and_check(c: &Container, killed_at: &str, identity_before: Option<String>) {
    // The pause is the container's environment: remove it by starting a replacement on the same volume.
    let unpaused = c.restart_without_pause();
    unpaused.wait_runs(1);
    let out = unpaused.admin_sql(PASSWORD_A, "SELECT current_user");
    assert!(
        out.ok && out.stdout.trim() == "admin",
        "after a kill at {killed_at}: {}\n{}",
        out.stderr,
        unpaused.logs()
    );
    assert!(unpaused.agent(&["status"], None).ok);

    let identity_after = unpaused.system_identifier_while_running();
    if let Some(before) = identity_before {
        assert_eq!(
            Some(before),
            identity_after,
            "a cluster that existed was initialized again after a kill at {killed_at}"
        );
    }
    let log = unpaused.logs();
    assert!(
        !log.contains("PANIC") && !log.contains("FATAL:  data directory"),
        "after a kill at {killed_at}:\n{log}"
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn existing_data_is_never_initialized_over() {
    let c = started();
    // The admin owns the databases it creates, and so their public schema.
    assert!(c.admin_sql(PASSWORD_A, "CREATE DATABASE keepdb").ok);
    let sql = c.sql_as(
        "admin",
        PASSWORD_A,
        "keepdb",
        "CREATE TABLE keep (v int); INSERT INTO keep VALUES (42)",
    );
    assert!(sql.ok, "{}", sql.stderr);
    c.stop();
    let identity = c.system_identifier().expect("the cluster is on the volume");

    c.start();
    c.wait_runs(2);
    let rows = c.sql_as("admin", PASSWORD_A, "keepdb", "SELECT v FROM keep");
    assert_eq!(rows.stdout.trim(), "42", "{}", c.logs());
    c.stop();
    assert_eq!(c.system_identifier(), Some(identity));
    assert!(
        c.logs()
            .contains("the cluster exists: it is not initialized again")
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_stop_with_an_open_idle_connection_is_fast_and_clean() {
    let c = started();
    // A session that stays open and idle: psql waits for input on its stdin.
    let mut idle = std::process::Command::new("docker")
        .args([
            "exec",
            "-i",
            "-e",
            &format!("PGPASSWORD={PASSWORD_A}"),
            &c.name,
            &format!("/usr/lib/postgresql/{}/bin/psql", major()),
            "-h",
            "127.0.0.1",
            "-U",
            "admin",
            "-d",
            "postgres",
            "-X",
            "-q",
            "-A",
            "-t",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write;
    idle.stdin
        .as_mut()
        .unwrap()
        .write_all(b"SELECT 1;\n")
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let n = c.superuser_sql(
            "SELECT count(*) FROM pg_stat_activity WHERE usename = 'admin' AND state = 'idle'",
        );
        if n.stdout.trim() == "1" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the idle session did not appear"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let took = c.stop();
    let _ = idle.kill();
    let _ = idle.wait();
    assert!(
        took.as_secs() < 20,
        "the stop took {took:?}; the container OS allows 30 seconds"
    );
    assert_eq!(c.exit_code(), 0, "{}", c.logs());
    let log = c.logs();
    assert!(
        log.contains("step=checkpoint") && log.contains("step=shutdown"),
        "{log}"
    );
    assert!(log.contains("received fast shutdown request"), "{log}");

    // Nothing was left to recover: the next start is not a crash recovery.
    c.start();
    c.wait_runs(2);
    let log = c.logs();
    assert!(
        !log.contains("not properly shut down") && !log.contains("automatic recovery in progress"),
        "{log}"
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn an_unplanned_stop_is_a_crash_recovery_and_the_agent_exits_non_zero() {
    let c = started();
    let pid = c.superuser_sql("SELECT pg_postmaster_start_time() IS NOT NULL; SELECT split_part(pg_read_file('postmaster.pid'), E'\\n', 1)");
    let pid = pid.stdout.lines().last().unwrap().trim().to_owned();
    assert!(docker(&["exec", &c.name, "sh", "-c", &format!("kill -9 {pid}")]).ok);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while c.running() {
        assert!(
            std::time::Instant::now() < deadline,
            "the agent kept running without an engine"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert_ne!(c.exit_code(), 0);
    c.start();
    c.wait_runs(2);
    assert!(c.admin_sql(PASSWORD_A, "SELECT 1").ok);
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn lock_files_that_name_a_live_process_do_not_keep_the_engine_from_starting() {
    let c = started();
    c.kill();
    // A process of the engine's user, as the agent's threads are: what the
    // engine takes for another engine, when it has the PID the killed one had.
    let next = c.start_after(&format!(
        r#"data=/var/lib/postgresql/{major}/data
mkdir -p /run/postgresql
chown postgres:postgres /run/postgresql
setpriv --reuid=postgres --regid=postgres --clear-groups sleep 600 &
for file in $data/postmaster.pid /run/postgresql/.s.PGSQL.5432.lock; do
    printf '%s\n%s\n' $! $data > $file
    chown postgres:postgres $file
    chmod 600 $file
done"#,
        major = major()
    ));
    next.wait_runs(1);
    assert!(next.admin_sql(PASSWORD_A, "SELECT 1").ok);
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_lock_file_of_an_engine_that_runs_stays() {
    let c = started();
    let lock = || {
        c.superuser_sql("SELECT pg_read_file('postmaster.pid')")
            .stdout
    };
    let before = lock();
    // A second agent in the same container, on the same data directory.
    let second = c.agent(&["run"], None);
    assert!(!second.ok, "{}", second.stderr);
    let said = format!("{}{}", second.stdout, second.stderr);
    // The agent's own lock on the data directory, or the engine's refusal.
    assert!(
        said.contains("is locked by another process")
            || said.contains(r#"lock file "postmaster.pid" already exists"#),
        "{said}"
    );
    assert_eq!(lock(), before);
    assert!(c.admin_sql(PASSWORD_A, "SELECT 1").ok);
}

/// Sets `settings` for the whole server, past the agent.
fn alter_system(c: &Container, settings: &[&str]) {
    for setting in settings {
        let out = c.superuser_sql(&format!("ALTER SYSTEM SET {setting}"));
        assert!(out.ok, "{setting}: {}", out.stderr);
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn no_log_line_and_no_statistics_view_holds_the_password_hash() {
    let c = started();
    // The most talkative settings there are. No customer can set them: the
    // superuser does, for the whole server, and the engine starts again with them,
    // so that the agent's start-up statements run under them too.
    alter_system(
        &c,
        &[
            "log_statement = 'all'",
            "log_min_duration_statement = 0",
            "log_min_messages = 'debug1'",
            "log_transaction_sample_rate = 1",
            "debug_print_parse = on",
            "debug_print_rewritten = on",
            "debug_print_plan = on",
            "pg_stat_statements.track = 'all'",
        ],
    );
    c.stop();
    c.start();
    c.wait_runs(2);

    // A second hash, set while the engine runs, and a refused one.
    let out = c.agent(&["set-admin-hash"], Some(HASH_B));
    assert!(out.ok, "{}", out.stderr);
    assert!(
        c.admin_sql(PASSWORD_B, "SELECT 1").ok,
        "the new hash does not let its password in"
    );
    assert!(!c.admin_sql(PASSWORD_A, "SELECT 1").ok);
    let bad = c.agent(
        &["set-admin-hash"],
        Some("SCRAM-SHA-256$4096:EBESExQVFhcYGRobHB0eHw==$short:short"),
    );
    assert!(!bad.ok);
    let plain = c.agent(&["set-admin-hash"], Some(PASSWORD_A));
    assert!(!plain.ok);
    // The agent keeps its start-up hash in the configuration file; a reload would put it back, so the test stops here.

    let mut secrets = vec![PASSWORD_A.to_owned(), PASSWORD_B.to_owned()];
    for hash in [HASH_A, HASH_B] {
        secrets.push(hash.to_owned());
        // The parts of the verifier: salt, stored key, server key.
        let (_, rest) = hash.split_once(':').unwrap();
        let (salt, keys) = rest.split_once('$').unwrap();
        let (stored, server) = keys.split_once(':').unwrap();
        secrets.extend([salt.to_owned(), stored.to_owned(), server.to_owned()]);
    }

    let log = c.logs()
        + &bad.stderr
        + &bad.stdout
        + &plain.stderr
        + &plain.stdout
        + &out.stderr
        + &out.stdout;
    for secret in &secrets {
        assert!(
            !log.contains(secret.as_str()),
            "a log line holds {secret:?}:\n{log}"
        );
    }
    // The statements were logged at all: the check above looked at a log that talks.
    assert!(
        log.contains("statement:"),
        "the test's own statements were not logged"
    );

    // The statistics views, which the admin reads, do not hold them either.
    let views = c.admin_sql(PASSWORD_B, "SELECT coalesce(string_agg(query, E'\\n'), '') FROM pg_stat_statements; SELECT coalesce(string_agg(query, E'\\n'), '') FROM pg_stat_activity");
    assert!(views.ok, "{}", views.stderr);
    for secret in &secrets {
        assert!(
            !views.stdout.contains(secret.as_str()),
            "a statistics view holds {secret:?}"
        );
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_failed_statements_text_is_not_in_the_log() {
    // With temporary files logged: a message that would carry the statement too.
    let c = Container::run(&Options {
        config: &config_with(HASH_A, r#"{"log_temp_files":0,"work_mem":"64kB"}"#),
        env: &[],
    });
    c.wait_runs(1);
    let secret = "pw-of-a-failed-statement-7f3a";
    for failing in [
        // A typo in the role's name: the statement fails, and carries a password.
        format!("ALTER ROLE no_such_rolle PASSWORD '{secret}'"),
        // A run-time error: its message does not repeat the literal.
        format!("SELECT 1/0, '{secret}'"),
        // Inside a block: the statement would be in the error's CONTEXT.
        format!("DO $$ BEGIN ALTER ROLE no_such_rolle_in_a_block PASSWORD '{secret}'; END $$"),
        // A syntax error in EXECUTE: the statement would be in the error's QUERY.
        format!("DO $$ BEGIN EXECUTE 'SELEC ''{secret}'''; END $$"),
    ] {
        let failed = c.admin_sql(PASSWORD_A, &failing);
        assert!(!failed.ok, "{failing}");
    }
    let sorted = c.admin_sql(
        PASSWORD_A,
        &format!("SELECT g, '{secret}' FROM generate_series(1, 20000) g ORDER BY g DESC"),
    );
    assert!(sorted.ok, "{}", sorted.stderr);

    let log = c.logs();
    // The log talks about each of them: the checks below looked at a log that would show them.
    for message in [
        r#""no_such_rolle""#,
        "division by zero",
        r#""no_such_rolle_in_a_block""#,
        r#"syntax error at or near "SELEC""#,
        "temporary file:",
    ] {
        assert!(log.contains(message), "{message} is not in the log:\n{log}");
    }
    assert!(
        !log.contains(secret),
        "the log holds a statement's text:\n{log}"
    );
    for line in ["STATEMENT:", "CONTEXT:", "QUERY:", "DETAIL:"] {
        assert!(!log.contains(line), "{line} is in the log:\n{log}");
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_customers_settings_do_not_stop_the_agents_own_work() {
    // None of them is the customer's to set: the superuser does. They are in
    // force at the next start, when the agent creates the extensions and the admin.
    let c = started();
    alter_system(
        &c,
        &["default_transaction_read_only = on", "search_path = 'nope'"],
    );
    c.stop();
    c.start();
    c.wait_runs(2);
    let out = c.agent(&["set-admin-hash"], Some(HASH_B));
    assert!(out.ok, "{}", out.stderr);
    assert!(c.admin_sql(PASSWORD_B, "SELECT 1").ok, "{}", c.logs());
    assert!(c.agent(&["status"], None).ok);
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_reload_takes_the_admins_name_from_the_configuration() {
    // Started without an admin: the name comes with the reload.
    let c = Container::run(&Options {
        config: "{}",
        env: &[],
    });
    c.wait_runs(1);
    for user in ["app_owner", "other_owner"] {
        let config = format!(r#"{{"admin":{{"user":"{user}","password_hash":"{HASH_A}"}}}}"#);
        std::fs::write(c.config_path(), config).unwrap();
        assert!(docker(&["kill", "-s", "HUP", &c.name]).ok);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !c.sql_as(user, PASSWORD_A, "postgres", "SELECT 1").ok {
            assert!(
                std::time::Instant::now() < deadline,
                "{user} cannot log in: {}",
                c.logs()
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_volume_with_another_majors_cluster_gets_no_new_one() {
    let c = started();
    c.stop();
    let (own, other) = (major(), major() - 1);
    let moved = docker(&[
        "run",
        "--rm",
        "--user",
        "999",
        "--entrypoint",
        "mv",
        "--volumes-from",
        &c.name,
        &image(),
        &format!("/var/lib/postgresql/{own}"),
        &format!("/var/lib/postgresql/{other}"),
    ]);
    assert!(moved.ok, "{}", moved.stderr);

    c.start();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while c.running() {
        assert!(
            std::time::Instant::now() < deadline,
            "the agent runs: {}",
            c.logs()
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert_ne!(c.exit_code(), 0);
    let log = c.logs();
    assert!(
        log.contains(&format!(
            "a cluster of version {other}, this image runs {own}"
        )),
        "{log}"
    );
    assert_eq!(
        c.system_identifier(),
        None,
        "a cluster was made next to the other"
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn what_would_keep_the_engine_from_starting_is_refused() {
    let config = |parameters: &str| {
        format!(
            r#"{{"instance":{{"memory_mib":1024}},"admin":{{"password_hash":"{HASH_A}"}},"parameters":{parameters}}}"#
        )
    };
    // Accepted, and needing a restart: the engine starts with it.
    let accepted = r#"{"max_connections":10,"reserved_connections":4,"shared_buffers":"300MB"}"#;
    let c = Container::run(&Options {
        config: &config("{}"),
        env: &[],
    });
    c.wait_runs(1);
    std::fs::write(c.config_path(), config(accepted)).unwrap();
    c.stop();
    c.start();
    c.wait_runs(2);
    let show = |what: &str| {
        c.superuser_sql(&format!("SHOW {what}"))
            .stdout
            .trim()
            .to_owned()
    };
    assert_eq!(show("shared_buffers"), "300MB", "{}", c.logs());

    let refused = [
        r#"{"wal_level":"minimal"}"#,
        r#"{"max_wal_senders":0}"#,
        r#"{"huge_pages":"on"}"#,
        r#"{"max_connections":2}"#,
        r#"{"max_connections":10,"reserved_connections":8}"#,
        r#"{"shared_buffers":"2GB"}"#,
        r#"{"pre_auth_delay":"30s"}"#,
        r#"{"post_auth_delay":"30s"}"#,
        r#"{"fsync":"off"}"#,
        r#"{"full_page_writes":"off"}"#,
        r#"{"data_sync_retry":"on"}"#,
        r#"{"superuser_reserved_connections":0}"#,
        r#"{"max_connections":100000}"#,
    ];
    for bad in refused {
        let out = c.agent(&["apply-parameters", "-"], Some(bad));
        assert!(!out.ok, "{bad} was accepted: {}", out.stdout);
    }

    // In the configuration file at a start: refused, and the last accepted ones stay.
    for (start, bad) in (3..).zip([refused[0], refused[3], refused[5], refused[6]]) {
        std::fs::write(c.config_path(), config(bad)).unwrap();
        c.stop();
        c.start();
        c.wait_runs(start);
        assert_eq!(show("shared_buffers"), "300MB", "{bad}: {}", c.logs());
    }
    assert!(c.logs().contains("the parameters are refused"));
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn every_developer_option_is_refused() {
    let c = started();
    let names =
        c.superuser_sql("SELECT name FROM pg_settings WHERE category = 'Developer Options'");
    assert!(names.stdout.lines().count() > 10, "{}", names.stderr);
    for name in names.stdout.lines() {
        let change = format!(r#"{{"{name}":"1"}}"#);
        let out = c.agent(&["apply-parameters", "-"], Some(&change));
        assert!(
            out.stderr.contains("not on the allowlist"),
            "{name}: {}{}",
            out.stdout,
            out.stderr
        );
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn an_engine_that_answers_no_one_still_takes_up_a_change() {
    let c = started();
    // A delay of every connection, put where the agent would not put it.
    let script = format!(
        "D=/var/lib/postgresql/{m}/data; echo \"pre_auth_delay = '30s'\" >> $D/conf.d/20-parameters.conf && /usr/lib/postgresql/{m}/bin/pg_ctl reload -D $D",
        m = major()
    );
    let set = docker(&["exec", "-u", "postgres", &c.name, "sh", "-c", &script]);
    assert!(set.ok, "{}", set.stderr);
    std::thread::sleep(std::time::Duration::from_secs(1));
    let status = c.agent(&["status"], None);
    assert!(status.stdout.contains("starting"), "{}", status.stdout);

    let out = c.agent(&["apply-parameters", "-"], Some("{}"));
    assert!(out.ok, "{}", out.stderr);
    std::thread::sleep(std::time::Duration::from_secs(1));
    let status = c.agent(&["status"], None);
    assert!(status.stdout.contains("running"), "{}", status.stdout);
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_agent_keeps_its_connections_when_the_customers_take_all_theirs() {
    let c = Container::run(&Options {
        config: &config_with(HASH_A, r#"{"max_connections":10}"#),
        env: &[],
    });
    c.wait_runs(1);
    let env = format!("PGPASSWORD={PASSWORD_A}");
    let psql = format!("/usr/lib/postgresql/{}/bin/psql", major());
    for _ in 0..10 {
        let held = docker(&[
            "exec",
            "-d",
            "-e",
            &env,
            &c.name,
            &psql,
            "-h",
            "127.0.0.1",
            "-U",
            "admin",
            "-d",
            "postgres",
            "-c",
            "SELECT pg_sleep(600)",
        ]);
        assert!(held.ok, "{}", held.stderr);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let out = c.admin_sql(PASSWORD_A, "SELECT 1");
        if out
            .stderr
            .contains("remaining connection slots are reserved")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the slots did not fill: {}{}",
            out.stdout,
            out.stderr
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert_eq!(status(&c)["state"], "running");
    assert!(c.stop().as_secs() < 25);
    let log = c.logs();
    assert!(log.contains("the engine shut down cleanly"), "{log}");
    assert!(
        !log.contains("the checkpoint before the stop failed"),
        "{log}"
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_database_service_drives_the_engine_and_hears_how_it_is() {
    const VALUE: &str = "7777kB";
    let desired = |max: u32, work_mem: &str, more: &str| {
        format!(
            r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{"max_connections":{max},"work_mem":"{work_mem}"{more}}}}}"#,
            major()
        )
    };
    let stub = Stub::start();
    // Declared after the stub, so removed before it: the stub's network must be empty.
    let c = Container::run_with(
        &Options {
            config: r#"{"service":{"endpoint":"https://stub:8443","metadata_endpoint":"http://stub:8080"}}"#,
            env: &[],
        },
        &stub.agent_args(),
    );

    // The first start waits: no cluster is made while the service says nothing,
    // and no certificate is asked for: it may want a restore test.
    stub.wait_report(0, &[r#""state":"stopped""#, r#""health":"unavailable""#]);
    assert_eq!(c.runs(), 0, "{}", c.logs());
    assert!(!c.logs().contains("step=initdb"), "{}", c.logs());
    assert!(stub.signing_requests().is_empty());

    stub.desire(&desired(150, VALUE, ""));
    stub.certify_by(0, &Authority::default());
    c.wait_runs(1);
    let show = |what: &str| {
        c.superuser_sql(&format!("SHOW {what}"))
            .stdout
            .trim()
            .to_owned()
    };
    assert_eq!(show("max_connections"), "150");
    assert_eq!(show("work_mem"), VALUE);
    let minor = format!(r#""engine_minor_version":"{}."#, major());
    stub.wait_report(
        0,
        &[r#""state":"running""#, r#""health":"healthy""#, &minor],
    );

    // One parameter is applied, the other waits for a restart and is named.
    stub.desire(&desired(160, "9MB", ""));
    stub.wait_report(0, &[r#""pending_restart":["max_connections"]"#]);
    assert_eq!(show("work_mem"), "9MB");
    assert_eq!(show("max_connections"), "150");

    // A refused one changes nothing, and the report says the engine is not as desired.
    stub.desire(&desired(160, "9MB", r#","listen_addresses":"10.1.2.3""#));
    stub.wait_report(0, &[r#""health":"degraded""#]);
    assert_eq!(show("work_mem"), "9MB");
    assert!(c.running());
    assert!(!c.logs().contains("10.1.2.3"), "{}", c.logs());

    // The service goes away: the engine runs on, and a restart needs no desired state.
    stub.stop();
    c.stop();
    c.start();
    c.wait_runs(2);
    assert_eq!(show("max_connections"), "160");
    assert_eq!(show("work_mem"), "9MB");
    assert!(!c.logs().contains("stub-token"), "{}", c.logs());
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_stop_is_reported() {
    let stub = Stub::start();
    stub.desire(&format!(
        r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}}}}"#,
        major()
    ));
    let c = Container::run_with(
        &Options {
            config: r#"{"service":{"endpoint":"https://stub:8443","metadata_endpoint":"http://stub:8080"}}"#,
            env: &[],
        },
        &stub.agent_args(),
    );
    c.wait_runs(1);
    stub.wait_report(0, &[r#""state":"running""#]);
    let took = c.stop();
    assert!(took.as_secs() < 20, "the stop took {took:?}");
    assert_eq!(c.exit_code(), 0, "{}", c.logs());
    assert!(
        stub.reports()
            .last()
            .unwrap()
            .contains(r#""state":"stopped""#),
        "{:?}",
        stub.reports()
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_parameter_off_the_allowlist_is_refused_by_name() {
    // An old denylist's, an unknown one, and one that only 19 has.
    let mut off = vec!["fsync", "no_such_parameter"];
    if major() == 18 {
        off.push("log_autoanalyze_min_duration");
    }
    let c = started();
    for name in &off {
        let change = format!(r#"{{"work_mem":"9MB","{name}":"1"}}"#);
        let out = c.agent(&["apply-parameters", "-"], Some(&change));
        assert!(!out.ok, "{name} was accepted");
        assert!(
            out.stderr.contains(name) && out.stderr.contains("not on the allowlist"),
            "{}",
            out.stderr
        );
    }

    // At a start: from the configuration file, and from a file an earlier agent wrote.
    let file = format!(
        "/var/lib/postgresql/{}/data/conf.d/20-parameters.conf",
        major()
    );
    let written = docker(&[
        "exec",
        "-u",
        "postgres",
        &c.name,
        "sh",
        "-c",
        &format!("echo \"log_statement = 'all'\" >> {file}"),
    ]);
    assert!(written.ok, "{}", written.stderr);
    for (start, name) in (2..).zip(&off) {
        let config = config_with(HASH_A, &format!(r#"{{"{name}":"1"}}"#));
        std::fs::write(c.config_path(), config).unwrap();
        c.stop();
        c.start();
        c.wait_runs(start);
        let log = c.logs();
        assert!(
            log.contains(&format!("{name:?} is not on the allowlist")),
            "{log}"
        );
        // What was accepted before stays.
        assert_eq!(c.superuser_sql("SHOW max_connections").stdout.trim(), "150");
    }
    assert!(
        c.logs()
            .contains(r#""log_statement" is not on the allowlist"#)
    );
    assert_eq!(c.superuser_sql("SHOW log_statement").stdout.trim(), "none");
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn an_upgrade_keeps_what_an_open_prepared_transaction_needs() {
    // What version 0.1.0 accepted and wrote: one name on the allowlist, one not.
    let config = config_with(
        HASH_A,
        r#"{"max_prepared_transactions":10,"synchronous_commit":"local"}"#,
    );
    let c = Container::run(&Options {
        config: &config_with(HASH_A, r#"{"max_prepared_transactions":10}"#),
        env: &[],
    });
    c.wait_runs(1);
    let prepared = c.superuser_sql(
        "BEGIN; CREATE TABLE held (v int); PREPARE TRANSACTION 'open-across-the-upgrade'",
    );
    assert!(prepared.ok, "{}", prepared.stderr);

    let file = format!(
        "/var/lib/postgresql/{}/data/conf.d/20-parameters.conf",
        major()
    );
    let written = docker(&[
        "exec",
        "-u",
        "postgres",
        &c.name,
        "sh",
        "-c",
        &format!(
            "printf '%s\\n' \"max_prepared_transactions = '10'\" \"synchronous_commit = 'local'\" > {file}"
        ),
    ]);
    assert!(written.ok, "{}", written.stderr);
    // The configuration file still holds the old set: it is refused as a whole.
    std::fs::write(c.config_path(), config).unwrap();
    c.stop();
    c.start();
    c.wait_runs(2);

    let show = |what: &str| {
        c.superuser_sql(&format!("SHOW {what}"))
            .stdout
            .trim()
            .to_owned()
    };
    assert_eq!(show("max_prepared_transactions"), "10", "{}", c.logs());
    assert_eq!(show("synchronous_commit"), "on");
    assert!(
        c.logs()
            .contains(r#""synchronous_commit" is not on the allowlist"#)
    );
    let committed = c.superuser_sql("COMMIT PREPARED 'open-across-the-upgrade'");
    assert!(committed.ok, "{}", committed.stderr);
}

/// The admin over the network, with more of libpq's connection string.
fn connect(c: &Container, password: &str, options: &str) -> Output {
    c.sql_as(
        "admin",
        password,
        &format!("dbname=postgres {options}"),
        "SELECT 1",
    )
}

/// As a client that verifies the server: `sslmode=verify-full` against `authority`.
fn connect_verified(c: &Container, password: &str, authority: &Authority) -> Output {
    let put = docker_stdin(
        &["exec", "-i", &c.name, "sh", "-c", "cat > /tmp/ca.pem"],
        Some(&authority.certificate()),
    );
    assert!(put.ok, "{}", put.stderr);
    connect(
        c,
        password,
        &format!("host={NAME} hostaddr=127.0.0.1 sslmode=verify-full sslrootcert=/tmp/ca.pem"),
    )
}

fn until(what: &str, c: &Container, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "waited in vain for {what}:\n{}",
            c.logs()
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

fn shown(c: &Container, what: &str) -> String {
    c.superuser_sql(&format!("SHOW {what}"))
        .stdout
        .trim()
        .to_owned()
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn every_network_connection_needs_tls() {
    let c = started();
    for allowed in [
        "sslmode=require",
        "sslmode=require ssl_min_protocol_version=TLSv1.2",
    ] {
        let out = connect(&c, PASSWORD_A, allowed);
        assert!(out.ok, "{allowed}: {}", out.stderr);
    }
    let plain = connect(&c, PASSWORD_A, "sslmode=disable");
    assert!(!plain.ok);
    assert!(plain.stderr.contains("pg_hba.conf"), "{}", plain.stderr);
    assert_eq!(shown(&c, "ssl_min_protocol_version"), "TLSv1.2");

    // No parameter changes it.
    for name in [
        "ssl",
        "ssl_min_protocol_version",
        "ssl_cert_file",
        "hba_file",
    ] {
        let out = c.agent(
            &["apply-parameters", "-"],
            Some(&format!(r#"{{"{name}":"off"}}"#)),
        );
        assert!(
            out.stderr.contains("not on the allowlist"),
            "{}",
            out.stderr
        );
    }
}

/// Shakes hands as a client that offers `ciphers` alone, and TLS 1.2 at most.
const HANDSHAKE: &str = r#"
import socket, ssl, sys
context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
context.check_hostname = False
context.verify_mode = ssl.CERT_NONE
context.maximum_version = ssl.TLSVersion.TLSv1_2
context.set_ciphers(sys.argv[2])
server = socket.create_connection((sys.argv[1], 5432), timeout=10)
server.sendall(bytes.fromhex("0000000804d2162f"))
assert server.recv(1) == b"S"
print(context.wrap_socket(server).cipher()[0])
"#;

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_client_with_cbc_suites_alone_is_refused() {
    let stub = Stub::start();
    let c = Container::launch(
        &Options {
            config: &config_with(HASH_A, "{}"),
            env: &[],
        },
        &stub.agent_args(),
        Some(&self_signed()),
    );
    c.wait_runs(1);
    let handshake = |ciphers: &str| stub.python(HANDSHAKE, &[&c.name, ciphers]);
    let aead = handshake("ECDHE-ECDSA-AES128-GCM-SHA256");
    assert!(aead.ok, "{}\n{}", aead.stderr, c.logs());
    let cbc = handshake(
        "ECDHE-ECDSA-AES128-SHA:ECDHE-ECDSA-AES256-SHA:ECDHE-ECDSA-AES128-SHA256:ECDHE-ECDSA-AES256-SHA384",
    );
    assert!(!cbc.ok, "{}", cbc.stdout);
    assert!(cbc.stderr.contains("handshake failure"), "{}", cbc.stderr);
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn before_the_first_certificate_no_one_comes_in_over_the_network() {
    // A service that serves neither certificates nor the administrator.
    let stub = Stub::start();
    stub.desire(&format!(
        r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}}}}"#,
        major()
    ));
    let c = Container::run_with(
        &Options {
            config: &format!(
                r#"{{"admin":{{"password_hash":"{HASH_A}"}},"service":{{"endpoint":"https://stub:8443","metadata_endpoint":"http://stub:8080"}}}}"#
            ),
            env: &[],
        },
        &stub.agent_args(),
    );
    c.wait_runs(1);
    stub.wait_report(0, &[r#""state":"running""#, r#""health":"degraded""#]);
    assert_eq!(shown(&c, "ssl"), "off");
    for mode in ["sslmode=disable", "sslmode=prefer", "sslmode=require"] {
        assert!(!connect(&c, PASSWORD_A, mode).ok, "{mode}");
    }
    // It asks again, and goes on reading and reporting.
    until("a second request", &c, || {
        stub.signing_requests().len() >= 2
    });
    assert!(
        stub.reports()
            .iter()
            .all(|r| !r.contains("certificate_expires_at") && !r.contains("admin_password")),
        "{:?}",
        stub.reports()
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_services_certificate_and_password_reach_the_engine_and_are_renewed() {
    let desired = |version: &str, hash: &str| {
        format!(
            r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}},"admin":{{"user":"admin","password_version":"{version}","password_verifier":"{hash}"}}}}"#,
            major()
        )
    };
    let stub = Stub::start();
    stub.desire(&desired("v-1", HASH_A));
    // A password in the file, which the service's replaces for good.
    let c = Container::run_with(
        &Options {
            config: &format!(
                r#"{{"admin":{{"password_hash":"{HASH_A}"}},"service":{{"endpoint":"https://stub:8443","metadata_endpoint":"http://stub:8080"}}}}"#
            ),
            env: &[],
        },
        &stub.agent_args(),
    );
    let first = Authority::default();
    // Near its expiry: a start of the agent with it asks for the next one at once.
    let soon = format_utc(SystemTime::now() + Duration::from_secs(3600));
    stub.certify(0, |body| first.answer(body, VALID_UNTIL, &soon));
    c.wait_runs(1);
    stub.wait_report(
        0,
        &[
            r#""health":"healthy""#,
            r#""admin_password_version":"v-1""#,
            &format!(r#""certificate_expires_at":"{soon}""#),
        ],
    );
    let out = connect_verified(&c, PASSWORD_A, &first);
    assert!(out.ok, "{}\n{}", out.stderr, c.logs());

    // The key: the engine's user's alone, and in no backup of the data directory.
    let exec = |script: &str| docker(&["exec", "-u", "postgres", &c.name, "sh", "-c", script]);
    let mode = exec("stat -c '%a %U' /var/lib/postgresql/tls /var/lib/postgresql/tls/server.pem");
    assert_eq!(mode.stdout.trim(), "700 postgres\n600 postgres");
    let found = exec(&format!(
        "grep -rl 'PRIVATE KEY' /var/lib/postgresql/{}/data",
        major()
    ));
    assert_eq!(found.stdout.trim(), "");

    // A rotation: done with the report of its version.
    stub.desire(&desired("v-2", HASH_B));
    stub.wait_report(0, &[r#""admin_password_version":"v-2""#]);
    assert!(connect(&c, PASSWORD_B, "sslmode=require").ok);
    assert!(!connect(&c, PASSWORD_A, "sslmode=require").ok);

    // A renewal the engine cannot load: it goes on with the certificate it has.
    c.stop();
    c.start();
    c.wait_runs(2);
    let started_at = c.superuser_sql("SELECT pg_postmaster_start_time()").stdout;
    let second = Authority::default();
    stub.certify(1, |body| {
        let answer: Value =
            serde_json::from_str(&second.answer(body, VALID_UNTIL, "2097-01-01T00:00:00Z"))
                .unwrap();
        let chain = answer["certificate_chain"].as_str().unwrap();
        answer_with(
            &format!("{chain}{NO_CERTIFICATE}"),
            VALID_UNTIL,
            VALID_UNTIL,
        )
    });
    until("the refusal", &c, || {
        c.logs().contains("the new certificate is not in place")
    });
    assert!(connect_verified(&c, PASSWORD_B, &first).ok, "{}", c.logs());

    // The next one is loaded without a restart.
    stub.certify(2, |body| {
        second.answer(body, VALID_UNTIL, "2098-01-01T00:00:00Z")
    });
    stub.wait_report(0, &[r#""certificate_expires_at":"2098-01-01T00:00:00Z""#]);
    assert!(connect_verified(&c, PASSWORD_B, &second).ok, "{}", c.logs());
    assert!(!connect_verified(&c, PASSWORD_B, &first).ok);
    assert_eq!(
        c.superuser_sql("SELECT pg_postmaster_start_time()").stdout,
        started_at
    );
    assert!(
        !stub.reports().iter().any(|r| r.contains("2097-01-01")),
        "{:?}",
        stub.reports()
    );

    // A password changed with SQL gives way to the service's at the next start.
    assert!(
        c.superuser_sql("ALTER ROLE admin PASSWORD 'changed with SQL'")
            .ok
    );
    c.stop();
    c.start();
    c.wait_runs(3);
    until("the service's password", &c, || {
        connect(&c, PASSWORD_B, "sslmode=require").ok
    });

    // Without the service, a restart serves the certificate at once, and the
    // file's password does not come back over the rotated one.
    stub.stop();
    c.stop();
    c.start();
    c.wait_runs(4);
    let out = connect_verified(&c, PASSWORD_B, &second);
    assert!(out.ok, "{}\n{}", out.stderr, c.logs());
    assert!(!connect(&c, PASSWORD_A, "sslmode=require").ok);

    let log = c.logs();
    assert!(!log.contains("PRIVATE KEY"), "{log}");
    for hash in [HASH_A, HASH_B] {
        let (_, keys) = hash.rsplit_once('$').unwrap();
        for part in keys.split(':') {
            assert!(!log.contains(part), "{log}");
        }
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_certificate_the_engine_cannot_load_does_not_keep_it_down() {
    let signed = rcgen::generate_simple_self_signed(vec![NAME.into()]).unwrap();
    let broken = certificate_file(
        &signed.signing_key.serialize_pem(),
        &format!("{}{NO_CERTIFICATE}", signed.cert.pem()),
    );
    let c = Container::launch(
        &Options {
            config: &config_with(HASH_A, "{}"),
            env: &[],
        },
        &[],
        Some(&broken),
    );
    c.wait_runs(1);
    assert_eq!(shown(&c, "ssl"), "off", "{}", c.logs());
    assert!(c.logs().contains("which is removed"), "{}", c.logs());
    let left = docker(&["exec", &c.name, "ls", "/var/lib/postgresql/tls"]);
    assert_eq!(left.stdout.trim(), "");
}

/// A database with a service it reports to, ready for its customer.
struct Reporting {
    // Removed before the stub: the stub's network must be empty.
    c: Container,
    stub: Stub,
}

impl Reporting {
    fn start() -> Reporting {
        let db = Reporting::launch(&[]);
        db.c.wait_runs(1);
        db
    }

    /// As `start`, without waiting for the engine, with `env` for the agent.
    fn launch(env: &[(&str, &str)]) -> Reporting {
        let stub = Stub::start();
        stub.desire(&format!(
            r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}}}}"#,
            major()
        ));
        let config = format!(
            r#"{{"admin":{{"password_hash":"{HASH_A}"}},"service":{{"endpoint":"https://stub:8443","metadata_endpoint":"http://stub:8080"}}}}"#
        );
        let c = Container::launch(
            &Options {
                config: &config,
                env,
            },
            &stub.agent_args(),
            Some(&self_signed()),
        );
        Reporting { c, stub }
    }

    /// The `measurements` of every report so far that has them.
    fn all(&self) -> Vec<Value> {
        self.stub
            .reports()
            .iter()
            .filter_map(|r| {
                serde_json::from_str::<Value>(r)
                    .unwrap()
                    .get("measurements")
                    .cloned()
            })
            .collect()
    }

    /// The measurements of a report that was measured after this call.
    fn next(&self) -> Value {
        // The second from now: the first may have been measured before.
        let skip = self.all().len() + 1;
        let engine = |m: &Value| m["counters"].get("transactions").is_some();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            if let Some(m) = self.all().into_iter().skip(skip).find(engine) {
                return m;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no measurements: {:?}\n{}",
                self.stub.reports(),
                self.c.logs()
            );
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
}

fn counter(m: &Value, name: &str) -> u64 {
    m["counters"][name]
        .as_u64()
        .unwrap_or_else(|| panic!("no {name} in {m}"))
}

fn level(m: &Value, name: &str) -> u64 {
    m["levels"][name]
        .as_u64()
        .unwrap_or_else(|| panic!("no {name} in {m}"))
}

/// No counter of one run falls.
fn assert_never_falls(all: &[Value]) {
    for pair in all.windows(2) {
        if pair[0]["run"] != pair[1]["run"] {
            continue;
        }
        for (name, value) in pair[1]["counters"].as_object().unwrap() {
            if let Some(before) = pair[0]["counters"][name].as_u64() {
                assert!(value.as_u64().unwrap() >= before, "{name} fell: {pair:?}");
            }
        }
    }
}

fn transactions(n: usize) -> String {
    "SELECT 1;\n".repeat(n)
}

/// What autovacuum and the engine's own upkeep may add between two reports.
const UPKEEP: u64 = 100;

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn what_is_measured_moves_by_what_the_load_did() {
    let db = Reporting::start();
    let c = &db.c;
    // The service's password, set during the run: the agent's sessions for it
    // are not the customer's.
    db.stub.desire(&format!(
        r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}},"admin":{{"user":"admin","password_version":"v1","password_verifier":"{HASH_A}"}}}}"#,
        major()
    ));
    db.stub
        .wait_report(0, &[r#""admin_password_version":"v1""#]);
    let idle = db.next();
    for name in ["new_connections", "failed_logins"] {
        assert_eq!(counter(&idle, name), 0, "{idle}");
    }
    assert_eq!(level(&idle, "open_connections"), 0, "{idle}");
    assert!(counter(&idle, "transactions") < UPKEEP, "{idle}");

    // 5 connections: one with 1000 transactions, two that write (the second
    // after `\c`), one that raises what looks like failed logins, one that
    // stays open.
    let load = c.admin_sql(PASSWORD_A, &transactions(1000));
    assert!(load.ok, "{}", load.stderr);
    let written = c.admin_sql(
        PASSWORD_A,
        "CREATE DATABASE appdb;\n\\c appdb\n\
         CREATE SCHEMA app; CREATE TABLE app.t AS SELECT g, repeat('x', 1000) AS x FROM generate_series(1, 50000) g;\n\
         CHECKPOINT;",
    );
    // The admin may not checkpoint; what it wrote is enough for the log.
    assert!(
        !written.ok && written.stderr.contains("CHECKPOINT"),
        "{}",
        written.stderr
    );
    let raised = c.admin_sql(
        PASSWORD_A,
        "DO $$ BEGIN RAISE EXCEPTION USING ERRCODE = '28P01', MESSAGE = E'no\\n2026-01-01 00:00:00.000 UTC [1] 28P01 [authentication] FATAL:  made up'; END $$;",
    );
    assert!(!raised.ok);
    // 3 failed logins, and two refusals that are none. Each asks for TLS:
    // libpq would otherwise try again without it, which the engine refuses too.
    let psql = format!("/usr/lib/postgresql/{}/bin/psql", major());
    let refused = |user: &str, password: &str, database: &str| {
        let env = format!("PGPASSWORD={password}");
        let to = format!("host=127.0.0.1 sslmode=require user={user} dbname={database}");
        let out = docker(&["exec", "-e", &env, &c.name, &psql, &to, "-c", "SELECT 1"]);
        assert!(!out.ok, "{user} came into {database}");
    };
    refused("admin", "wrong", "postgres");
    refused("admin", "wrong", "postgres");
    refused("nobody", "x", "postgres");
    refused("admin", PASSWORD_A, "no_such_db");
    refused("admin", PASSWORD_A, "origin_agent");
    let held = format!("PGPASSWORD={PASSWORD_A}");
    let psql = format!("/usr/lib/postgresql/{}/bin/psql", major());
    let out = docker(&[
        "exec",
        "-d",
        "-e",
        &held,
        &c.name,
        &psql,
        "-h",
        "127.0.0.1",
        "-U",
        "admin",
        "-d",
        "postgres",
        "-c",
        "SELECT pg_sleep(600)",
    ]);
    assert!(out.ok, "{}", out.stderr);

    let after = db.next();
    let grew = |name: &str| counter(&after, name) - counter(&idle, name);
    assert!(
        (1000..1000 + 3 * UPKEEP).contains(&grew("transactions")),
        "{idle} {after}"
    );
    assert_eq!(counter(&after, "new_connections"), 5, "{after}");
    assert_eq!(counter(&after, "failed_logins"), 3, "{after}\n{}", c.logs());
    assert_eq!(level(&after, "open_connections"), 1, "{after}");
    // 50 MB of rows were written, and their log.
    assert!(grew("write_bytes") > 50_000_000, "{idle} {after}");
    assert!(level(&after, "storage_used_bytes") > 0);
    assert!(counter(&after, "cpu_milliseconds") > 0);
    // A volume on tmpfs has no device to measure.
    if std::env::var("ORIGIN_DB_TEST_VOLUME_DIR").is_err() {
        assert!(counter(&after, "disk_write_bytes") > 0, "{after}");
        counter(&after, "disk_read_bytes");
    }
    assert!(
        c.logs()
            .contains("password authentication failed for user \"nobody\"")
    );
    let all = db.all();
    assert_never_falls(&all);
    assert!(all.iter().all(|m| m["run"] == all[0]["run"]));

    // A flood of failed logins is counted and passed on, and the engine answers.
    let flood = docker(&[
        "exec",
        "-e",
        "PGPASSWORD=wrong",
        &c.name,
        "sh",
        "-c",
        &format!(
            "for i in $(seq 200); do {psql} 'host=127.0.0.1 sslmode=require user=flood dbname=postgres' -c 'SELECT 1' & done; wait"
        ),
    ]);
    assert!(flood.ok, "{}", flood.stderr);
    let flooded = db.next();

    let flood_refused = c
        .logs()
        .matches("password authentication failed for user \"flood\"")
        .count() as u64;
    assert!(flood_refused > 0);
    assert_eq!(
        counter(&flooded, "failed_logins"),
        3 + flood_refused,
        "{flooded}"
    );

    // Names that hold a severity hide nothing, and a role that may not log in
    // is refused like a wrong password.
    let may_not = c.admin_sql(PASSWORD_A, "CREATE ROLE nl NOLOGIN PASSWORD 'x'");
    assert!(may_not.ok, "{}", may_not.stderr);
    refused("'LOG:  x'", "x", "postgres");
    refused("admin", "wrong", "'ERROR:  '");
    refused("nl", "x", "postgres");
    let named = db.next();
    assert_eq!(
        counter(&named, "failed_logins"),
        counter(&flooded, "failed_logins") + 3,
        "{named}\n{}",
        c.logs()
    );

    // A restart of the agent: a new run, whose counters begin at 0.
    c.kill();
    c.start();
    c.wait_runs(2);
    let skip = db.all().len();
    let again = db.next();
    assert_ne!(again["run"], named["run"], "{:?}", &db.all()[skip..]);
    assert_eq!(counter(&again, "failed_logins"), 0, "{again}");
    assert_eq!(counter(&again, "new_connections"), 0, "{again}");
    assert!(counter(&again, "transactions") < UPKEEP, "{again}");
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn no_counter_falls_or_jumps_after_a_dropped_database_or_a_crash() {
    let db = Reporting::start();
    let c = &db.c;
    let start = db.next();

    assert!(c.admin_sql(PASSWORD_A, "CREATE DATABASE doomed").ok);
    let load = c.sql_as("admin", PASSWORD_A, "doomed", &transactions(500));
    assert!(load.ok, "{}", load.stderr);
    let before = db.next();
    assert!(counter(&before, "transactions") - counter(&start, "transactions") >= 500);
    assert!(c.admin_sql(PASSWORD_A, "DROP DATABASE doomed").ok);
    let dropped = db.next();
    let grew = counter(&dropped, "transactions") - counter(&before, "transactions");
    assert!(grew < UPKEEP, "{before} {dropped}");
    // One made again under the dropped one's name counts from 0.
    assert!(c.admin_sql(PASSWORD_A, "CREATE DATABASE doomed").ok);
    let load = c.sql_as("admin", PASSWORD_A, "doomed", &transactions(300));
    assert!(load.ok, "{}", load.stderr);
    let remade = db.next();
    let grew = counter(&remade, "transactions") - counter(&dropped, "transactions");
    assert!(
        (300..300 + 3 * UPKEEP).contains(&grew),
        "{dropped} {remade}"
    );
    let dropped = remade;

    // A crash inside the engine, which the agent survives. More is done after
    // it than the statistics held before: its values are above the old ones.
    let checkpointer =
        c.superuser_sql("SELECT pid FROM pg_stat_activity WHERE backend_type = 'checkpointer'");
    assert!(checkpointer.ok, "{}", checkpointer.stderr);
    let out = docker(&[
        "exec",
        &c.name,
        "sh",
        "-c",
        &format!("kill -9 {}", checkpointer.stdout.trim()),
    ]);
    assert!(out.ok, "{}", out.stderr);
    until("the engine to recover", c, || {
        c.admin_sql(PASSWORD_A, "SELECT 1").ok
    });
    let load = c.admin_sql(PASSWORD_A, &transactions(2000));
    assert!(load.ok, "{}", load.stderr);
    let after = db.next();
    assert_eq!(after["run"], start["run"]);
    let grew = counter(&after, "transactions") - counter(&dropped, "transactions");
    assert!(
        (2000..2000 + 3 * UPKEEP).contains(&grew),
        "{dropped} {after}"
    );
    assert_never_falls(&db.all());
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_agents_database_is_made_on_an_existing_cluster_and_is_not_the_admins() {
    let c = started();
    let owner = || {
        c.superuser_sql(
            "SELECT pg_get_userbyid(datdba), has_database_privilege('admin', oid, 'CONNECT') \
             FROM pg_database WHERE datname = 'origin_agent'",
        )
        .stdout
        .trim()
        .to_owned()
    };
    assert_eq!(owner(), "postgres|f");
    for refused in [
        "DROP DATABASE origin_agent",
        "ALTER DATABASE origin_agent CONNECTION LIMIT 0",
        "ALTER DATABASE origin_agent OWNER TO admin",
        "GRANT CONNECT ON DATABASE origin_agent TO admin; \\c origin_agent",
    ] {
        let out = c.admin_sql(PASSWORD_A, refused);
        let granted_nothing = out.stderr.contains("no privileges were granted");
        assert!(!out.ok || granted_nothing, "{refused}");
    }
    assert_eq!(owner(), "postgres|f");

    // A cluster of an earlier version has none: it gets it at its next start.
    let out = c.superuser_sql("DROP DATABASE origin_agent WITH (FORCE)");
    assert!(out.ok, "{}", out.stderr);
    let data = format!("/var/lib/postgresql/{}/data", major());
    let out = docker(&[
        "exec",
        &c.name,
        "rm",
        &format!("{data}/origin-agent-database"),
    ]);
    assert!(out.ok, "{}", out.stderr);
    c.stop();
    c.start();
    c.wait_runs(2);
    assert_eq!(owner(), "postgres|f");

    // A database of that name that is not the superuser's is left alone.
    let out = c.superuser_sql("ALTER DATABASE origin_agent OWNER TO admin");
    assert!(out.ok, "{}", out.stderr);
    c.stop();
    c.start();
    c.wait_runs(3);
    assert!(owner().starts_with("admin|"), "{}", owner());
    assert!(c.logs().contains("is not the agent's"), "{}", c.logs());
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn failed_logins_while_the_engine_is_set_up_are_in_no_counter() {
    // The engine listens, and the admin is not made yet.
    let db = Reporting::launch(&[("ORIGIN_DB_AGENT_PAUSE_AT", "admin")]);
    let c = &db.c;
    c.wait_step("admin");
    assert!(!c.admin_sql(PASSWORD_A, "SELECT 1").ok);
    assert!(
        c.logs()
            .contains("28P01 [authentication] admin@postgres FATAL:"),
        "{}",
        c.logs()
    );
    let out = docker(&["exec", &c.name, "touch", "/tmp/origin-agent-resume"]);
    assert!(out.ok, "{}", out.stderr);
    c.wait_runs(1);
    let first = db.next();
    assert_eq!(counter(&first, "failed_logins"), 0, "{first}");
    // From then on they are.
    assert!(!c.admin_sql("wrong", "SELECT 1").ok);
    let after = db.next();
    assert!(counter(&after, "failed_logins") > 0, "{after}");
}

/// The bucket of the tests' database, which no log and no report may name.
const BUCKET: &str = "bucket-that-stays-secret";

impl Reporting {
    /// The desired state with the backup location at `endpoint`.
    fn locate(&self, endpoint: &str, bucket: &str) {
        self.stub.desire(&format!(
            r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}},"backup_location":{{"endpoint":"{endpoint}","region":"r1","bucket":"{bucket}"}}}}"#,
            major()
        ));
    }

    /// The `archive` of the last report.
    fn archive(&self) -> Option<Value> {
        let report = self.stub.reports().pop()?;
        serde_json::from_str::<Value>(&report)
            .unwrap()
            .get("archive")
            .cloned()
    }

    fn wait_archive(&self, what: &str, holds: impl Fn(&Value) -> bool) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(150);
        loop {
            if let Some(archive) = self.archive().filter(&holds) {
                return archive;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no report of {what}: {:?}\n{:?}\n{}",
                self.stub.reports().pop(),
                self.stub.storage_requests(),
                self.c.logs()
            );
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }

    /// The segments uploaded so far.
    fn uploads(&self) -> usize {
        self.stub
            .storage_requests()
            .iter()
            .filter(|r| {
                r.starts_with(&format!("PUT /{BUCKET}/log/wal_005/")) && r.ends_with(" 200")
            })
            .count()
    }

    /// Neither the bucket nor a credential is said anywhere.
    fn assert_says_no_secret(&self) {
        let said = format!("{}{}", self.c.logs(), self.stub.reports().join("\n"));
        for secret in [
            BUCKET,
            "STUBACCESSKEYID",
            "stub-secret-key",
            "stub-session-token",
        ] {
            assert!(!said.contains(secret), "{secret} is said:\n{said}");
        }
    }
}

const STORAGE: &str = "https://stub:9000";

const AGENT_DATABASE: &str = "origin_agent";

/// The mark, as `backup.json` writes a time.
const MARK: &str =
    "SELECT to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\\\"T\\\"HH24:MI:SS\\\"Z\\\"') FROM mark";

fn all_archived(a: &Value) -> bool {
    a["backlog_bytes"] == 0 && a.get("reason").is_none() && a.get("restorable_until").is_some()
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_log_is_archived_from_the_location_on_and_the_location_stays() {
    let db = Reporting::start();
    let c = &db.c;
    db.next();
    assert_eq!(db.archive(), None);
    assert!(db.stub.storage_requests().is_empty());
    let started = c.superuser_sql("SELECT pg_postmaster_start_time()").stdout;

    db.locate(STORAGE, BUCKET);
    db.wait_archive("an archived log", all_archived);
    assert_eq!(
        c.superuser_sql("SELECT pg_postmaster_start_time()").stdout,
        started
    );
    // Nothing is written: a segment is closed all the same.
    let (first, closed) = (db.uploads(), std::time::Instant::now());
    until("another segment", c, || db.uploads() > first);
    assert!(closed.elapsed() < std::time::Duration::from_secs(70));

    // Another bucket is not used.
    db.locate(STORAGE, "another-bucket");
    db.wait_archive("another bucket", |a| a["reason"] == "location_changed");
    let before = db.uploads();
    assert!(
        c.superuser_sql("CREATE TABLE t (i int); SELECT pg_switch_wal()")
            .ok
    );
    until("an upload to the first bucket", c, || db.uploads() > before);
    assert!(
        !db.stub
            .storage_requests()
            .iter()
            .any(|r| r.contains("another-bucket"))
    );

    // Without the field, and after a restart, the location is the one kept.
    db.stub.desire(&format!(
        r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}}}}"#,
        major()
    ));
    db.wait_archive("no other bucket", all_archived);
    c.stop();
    let before = db.uploads();
    c.start();
    c.wait_runs(2);
    until("an upload after the restart", c, || db.uploads() > before);
    db.wait_archive("an archived log", all_archived);
    assert!(
        !db.stub
            .storage_requests()
            .iter()
            .any(|r| r.starts_with("DELETE"))
    );
    db.assert_says_no_secret();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn the_mark_advances_every_minute_and_never_goes_back() {
    let db = Reporting::start();
    let c = &db.c;
    db.next();
    let in_agent_database = |sql: &str| {
        let out = c.superuser_sql(&format!("\\c {AGENT_DATABASE}\n{sql}"));
        assert!(out.ok, "{}", out.stderr);
        out.stdout.trim().to_owned()
    };
    let marks = || in_agent_database("SELECT at FROM mark");
    // Which transaction wrote the row.
    let written_by = || in_agent_database("SELECT xmin FROM mark");
    assert_eq!(marks(), "");
    db.locate(STORAGE, BUCKET);
    until("a mark", c, || !marks().is_empty());
    let first = marks();
    until("the next mark", c, || marks() != first);
    assert_eq!(
        in_agent_database(&format!(
            "SELECT count(*), bool_and(at > '{first}' AND at <= now()) FROM mark"
        )),
        "1|t"
    );

    // As after a clock that was set back: the mark is ahead of the time.
    in_agent_database("UPDATE mark SET at = '2100-01-01T00:00:00Z'");
    let ahead = (marks(), written_by());
    until("a transaction of the agent's", c, || {
        written_by() != ahead.1
    });
    assert_eq!(marks(), ahead.0);

    // Nothing of it is the customer's to reach.
    assert!(
        !c.sql_as("admin", PASSWORD_A, AGENT_DATABASE, "SELECT at FROM mark")
            .ok
    );
    assert_eq!(
        c.superuser_sql("SELECT to_regclass('public.mark') IS NULL")
            .stdout
            .trim(),
        "t"
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn storage_that_refuses_is_away_or_hangs_holds_up_neither_commits_reports_nor_a_stop() {
    let db = Reporting::launch(&[("ORIGIN_DB_WALG_SEGMENT_TIMEOUT_SECS", "10")]);
    let c = &db.c;
    db.next();
    db.stub.storage("refuse");
    db.locate(STORAGE, BUCKET);
    let waits =
        |a: &Value| a["backlog_bytes"].as_u64() > Some(0) && a.get("backlog_since").is_some();
    db.wait_archive("a refusal", |a| {
        a["reason"] == "storage_refused" && waits(a)
    });
    assert!(
        c.superuser_sql("CREATE TABLE t (i int); SELECT pg_switch_wal()")
            .ok
    );

    // An endpoint may change: to one that does not answer.
    db.locate("https://stub:9", BUCKET);
    db.wait_archive("an endpoint that is away", |a| {
        a["reason"] == "storage_unreachable" && waits(a)
    });

    db.locate(STORAGE, BUCKET);
    db.stub.storage("");
    db.wait_archive("an archived log", all_archived);

    db.stub.storage("hang");
    let insert = "INSERT INTO t VALUES (1); SELECT pg_switch_wal()";
    let timed = std::time::Instant::now();
    assert!(c.superuser_sql(insert).ok);
    assert!(timed.elapsed() < std::time::Duration::from_secs(10));
    let reports = db.stub.reports().len();
    db.wait_archive("storage that hangs", |a| {
        a["reason"] == "storage_unreachable"
    });
    assert!(db.stub.reports().len() > reports);

    // A push that hangs when the stop comes is ended for it.
    let pushing = || docker(&["top", &c.name]).stdout.contains("wal-g wal-push");
    until("a push", c, pushing);
    let took = c.stop();
    assert!(took < std::time::Duration::from_secs(30), "{took:?}");
    assert_eq!(c.exit_code(), 0, "{}", c.logs());
    assert!(
        c.logs().contains("the engine shut down cleanly"),
        "{}",
        c.logs()
    );

    // What waited is archived once storage works again.
    db.stub.storage("");
    c.start();
    c.wait_runs(2);
    db.wait_archive("an archived log", all_archived);
    db.assert_says_no_secret();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_segment_is_never_overwritten_by_one_with_other_content() {
    let db = Reporting::start();
    let c = &db.c;
    db.next();
    db.locate(STORAGE, BUCKET);
    db.wait_archive("an archived log", all_archived);

    // Under the name of the segment the log is in: another one's content.
    let name = c
        .superuser_sql("SELECT pg_walfile_name(pg_current_wal_insert_lsn())")
        .stdout;
    let taken = db.stub.python(
        "import os, shutil, sys\n\
         d = '/tmp/s3/' + sys.argv[1] + '/'\n\
         other = sorted(n for n in os.listdir(d) if n.startswith('log%2Fwal_005%2F'))[0]\n\
         shutil.copy(d + other, d + 'log%2Fwal_005%2F' + sys.argv[2] + '.lz4')",
        &[BUCKET, name.trim()],
    );
    assert!(taken.ok, "{}", taken.stderr);
    assert!(
        c.superuser_sql("CREATE TABLE t (i int); SELECT pg_switch_wal()")
            .ok
    );
    db.wait_archive("a conflict", |a| {
        a["reason"] == "log_conflict" && a["backlog_bytes"].as_u64() > Some(0)
    });
    assert!(c.superuser_sql("INSERT INTO t VALUES (1)").ok);
    let overwrote = db
        .stub
        .storage_requests()
        .iter()
        .filter(|r| r.starts_with("PUT ") && r.contains(name.trim()))
        .count();
    assert_eq!(overwrote, 0);
    assert!(c.logs().contains("contents differ"), "{}", c.logs());
    db.assert_says_no_secret();
}

/// A kill after a segment's upload and before the engine notes it: the engine
/// archives it again, and the one in the location counts.
#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_segment_uploaded_and_not_noted_before_a_kill_counts_as_archived() {
    let db = Reporting::start();
    let c = &db.c;
    db.next();
    db.locate(STORAGE, BUCKET);
    db.wait_archive("an archived log", all_archived);

    db.stub.storage("hang-after-put:log/wal_005/");
    assert!(
        c.superuser_sql("CREATE TABLE t (i int); SELECT pg_switch_wal()")
            .ok
    );
    db.wait_held(0);
    let held = db.stub.held_uploads().remove(0);
    let segment = held
        .split("/wal_005/")
        .nth(1)
        .and_then(|object| object.split('.').next())
        .expect("a segment's object");
    let status = format!(
        "/var/lib/postgresql/{}/data/pg_wal/archive_status/{segment}",
        major()
    );
    let marked =
        |mark: &str| docker(&["exec", &c.name, "test", "-e", &format!("{status}.{mark}")]).ok;
    assert!(marked("ready"), "{}", c.logs());
    c.kill();
    db.stub.storage("");
    let skip = db.stub.reports().len();
    c.start();
    c.wait_runs(2);
    // A checkpoint may have removed the mark of an archived segment.
    until("the segment is archived", c, || !marked("ready"));
    db.stub.wait_report(skip, &[r#""backlog_bytes":0"#]);
    db.wait_archive("an archived log", all_archived);
    let uploads = db
        .stub
        .storage_requests()
        .iter()
        .filter(|r| r.starts_with("PUT ") && r.contains(segment) && r.ends_with(" 200"))
        .count();
    // The held upload was never answered with that: none followed it.
    assert_eq!(uploads, 0);
    db.assert_says_no_secret();
}

/// An object that is only a part of a segment is another content, which the log
/// tells apart from the agent's own failures, and WAL-G's message says why.
#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_segment_that_cannot_be_read_back_is_a_conflict() {
    let db = Reporting::start();
    let c = &db.c;
    db.next();
    db.locate(STORAGE, BUCKET);
    db.wait_archive("an archived log", all_archived);

    let name = c
        .superuser_sql("SELECT pg_walfile_name(pg_current_wal_insert_lsn())")
        .stdout;
    let cut = db.stub.python(
        "import os, sys\n\
         d = '/tmp/s3/' + sys.argv[1] + '/'\n\
         other = sorted(n for n in os.listdir(d) if n.startswith('log%2Fwal_005%2F'))[0]\n\
         data = open(d + other, 'rb').read()\n\
         open(d + 'log%2Fwal_005%2F' + sys.argv[2] + '.lz4', 'wb').write(data[:len(data) // 2])",
        &[BUCKET, name.trim()],
    );
    assert!(cut.ok, "{}", cut.stderr);
    assert!(
        c.superuser_sql("CREATE TABLE t (i int); SELECT pg_switch_wal()")
            .ok
    );
    db.wait_archive("a conflict", |a| {
        a["reason"] == "log_conflict" && a["backlog_bytes"].as_u64() > Some(0)
    });
    assert!(c.logs().contains("wal-g said: "), "{}", c.logs());
    assert!(c.logs().contains("unexpected EOF"), "{}", c.logs());
    db.assert_says_no_secret();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_database_whose_data_is_missing_gets_no_empty_one() {
    let stub = Stub::start();
    stub.storage("refuse");
    let db = Reporting {
        c: Container::launch(
            &Options {
                config: r#"{"service":{"endpoint":"https://stub:8443","metadata_endpoint":"http://stub:8080"}}"#,
                env: &[],
            },
            &stub.agent_args(),
            Some(&self_signed()),
        ),
        stub,
    };
    let made = db.stub.python(
        "import os, sys\n\
         d = '/tmp/s3/' + sys.argv[1]\n\
         os.makedirs(d)\n\
         open(d + '/log%2Fwal_005%2F000000010000000000000001.lz4', 'w').close()",
        &[BUCKET],
    );
    assert!(made.ok, "{}", made.stderr);
    db.locate(STORAGE, BUCKET);
    let c = &db.c;
    let data = format!("/var/lib/postgresql/{}/data", major());
    let has_data = || docker(&["exec", &c.name, "test", "-e", &data]).ok;

    // While it cannot be listed, it waits.
    db.wait_archive("a listing that is refused", |a| {
        a["reason"] == "storage_refused"
    });
    assert!(!has_data());

    db.stub.storage("");
    db.wait_archive("missing data", |a| a["reason"] == "data_missing");
    let last = db.stub.reports().pop().unwrap();
    assert!(last.contains(r#""state":"stopped""#), "{last}");
    assert!(!has_data());
    assert!(!c.logs().contains("step=initdb"), "{}", c.logs());
    assert!(c.stop() < std::time::Duration::from_secs(10));
    assert_eq!(c.exit_code(), 0, "{}", c.logs());
    db.assert_says_no_secret();
}

/// The `backups` the service asks for, as JSON: ids, kinds and `give_up_at`.
fn asked(backups: &[(&str, &str, &str)]) -> String {
    let entries: Vec<String> = backups
        .iter()
        .map(|(id, kind, give_up_at)| {
            format!(r#"{{"id":"{id}","kind":"{kind}","give_up_at":"{give_up_at}"}}"#)
        })
        .collect();
    format!("[{}]", entries.join(","))
}

const NO_END: &str = "2099-01-01T00:00:00Z";

fn soon(seconds: u64) -> String {
    format_utc(SystemTime::now() + Duration::from_secs(seconds))
}

impl Reporting {
    /// The desired state with the location and `backups` asked for.
    fn ask(&self, backups: &[(&str, &str, &str)]) {
        self.ask_at(BUCKET, backups);
    }

    fn ask_at(&self, bucket: &str, backups: &[(&str, &str, &str)]) {
        self.stub.desire(&format!(
            r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{"statement_timeout":"1s"}},"backup_location":{{"endpoint":"{STORAGE}","region":"r1","bucket":"{bucket}"}},"backups":{}}}"#,
            major(),
            asked(backups)
        ));
    }

    /// The entry of `id` in the last report.
    fn backup(&self, id: &str) -> Option<Value> {
        let report = self.stub.reports().pop()?;
        serde_json::from_str::<Value>(&report).unwrap()["backups"]
            .as_array()?
            .iter()
            .find(|b| b["id"] == id)
            .cloned()
    }

    fn wait_backup(&self, id: &str, state: &str) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        loop {
            if let Some(backup) = self.backup(id).filter(|b| b["state"] == state) {
                return backup;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{id} is not {state}: {:?}\n{:#?}\n{}",
                self.stub.reports().pop(),
                self.stub.storage_requests(),
                self.c.logs()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// The keys of the bucket.
    fn keys(&self) -> Vec<String> {
        let out = self.stub.python(
            "import sys; sys.path.insert(0, '/stub'); import s3; print('\\n'.join(s3.keys(sys.argv[1])))",
            &[BUCKET],
        );
        assert!(out.ok, "{}", out.stderr);
        out.stdout.lines().map(str::to_owned).collect()
    }

    /// How often an upload of a key that holds `part` was taken.
    fn taken(&self, part: &str) -> usize {
        self.stub
            .storage_requests()
            .iter()
            .filter(|r| r.starts_with("PUT ") && r.contains(part) && r.ends_with(" 200"))
            .count()
    }

    fn walg_runs(&self) -> bool {
        docker(&["top", &self.c.name])
            .stdout
            .contains("wal-g backup-push")
    }

    fn wait_held(&self, count: usize) {
        until("an upload is held", &self.c, || {
            self.stub.held_uploads().len() > count
        });
    }
}

/// Restores the on-demand backup `id` from its own prefix alone, in the agent's
/// container, and returns what `sql` says there in `database`.
fn restored(c: &Container, id: &str, name: &str, database: &str, sql: &str) -> String {
    let script = format!(
        r#"set -e
export WALG_S3_PREFIX=s3://{BUCKET}/on-demand/{id} AWS_ENDPOINT={STORAGE} AWS_REGION=r1
export AWS_S3_FORCE_PATH_STYLE=true AWS_EC2_METADATA_SERVICE_ENDPOINT=http://stub:8080
export SSL_CERT_FILE=/stub-ca.pem
bin=/usr/lib/postgresql/{major}/bin
d=$(mktemp -d /tmp/restore.XXXXXX)
/usr/local/bin/wal-g backup-fetch $d/data {name} >&2
cat > $d/data/postgresql.conf <<C
listen_addresses = ''
max_connections = 1000
max_worker_processes = 100
max_wal_senders = 100
max_prepared_transactions = 100
max_locks_per_transaction = 1024
unix_socket_directories = '$d'
restore_command = '/usr/local/bin/wal-g wal-fetch %f %p'
recovery_target = 'immediate'
recovery_target_action = 'promote'
C
echo 'local all all trust' > $d/data/pg_hba.conf
: > $d/data/pg_ident.conf
rm -f $d/data/postgresql.auto.conf
rm -rf $d/data/conf.d
touch $d/data/recovery.signal
$bin/pg_ctl -D $d/data -l $d/log -w start >&2 || {{ cat $d/log >&2; exit 1; }}
$bin/psql -h $d -U postgres -d {database} -Atc "{sql}"
$bin/pg_ctl -D $d/data -m immediate stop >&2
rm -rf $d
"#,
        major = major()
    );
    let out = docker_stdin(
        &["exec", "-i", "-u", "postgres", &c.name, "sh"],
        Some(&script),
    );
    assert!(out.ok, "the restore failed: {}", out.stderr);
    out.stdout.trim().to_owned()
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn each_backup_asked_for_is_taken_once_and_an_on_demand_one_stands_alone() {
    let db = Reporting::start();
    let c = &db.c;
    db.next();
    // More than one part of an upload.
    assert!(c
        .superuser_sql("CREATE TABLE t AS SELECT i, sha256(i::text::bytea) || sha256((-i)::text::bytea) AS noise FROM generate_series(1, 500000) i")
        .ok);
    let both = [
        ("daily-1", "scheduled", NO_END),
        ("mine-1", "on_demand", NO_END),
    ];
    db.ask(&both);
    let daily = db.wait_backup("daily-1", "complete");
    let mine = db.wait_backup("mine-1", "complete");
    for backup in [&daily, &mine] {
        for field in ["started_at", "restorable_from", "completed_at"] {
            assert!(backup[field].is_string(), "{backup}");
        }
        assert!(backup["size_bytes"].as_u64() > Some(1_000_000), "{backup}");
        assert!(backup.get("reason").is_none(), "{backup}");
    }
    let reports = db.stub.reports().join("\n");
    assert!(reports.contains(r#""state":"running""#), "{reports}");

    let keys = db.keys();
    assert!(keys.contains(&"scheduled/daily-1/backup.json".to_owned()));
    assert!(keys.contains(&"agent/check".to_owned()));
    assert!(
        !keys
            .iter()
            .any(|k| k.starts_with("scheduled/daily-1/wal_005/")),
        "{keys:?}"
    );
    assert!(
        keys.iter()
            .any(|k| k.starts_with("on-demand/mine-1/wal_005/")),
        "{keys:?}"
    );

    let record = db.stub.python(
        "import sys; print(open('/tmp/s3/' + sys.argv[1] + '/on-demand%2Fmine-1%2Fbackup.json').read())",
        &[BUCKET],
    );
    let record: Value = serde_json::from_str(&record.stdout).unwrap();
    assert_eq!(record["id"], "mine-1");
    assert_eq!(record["kind"], "on_demand");
    assert_eq!(record["engine_version"], major().to_string());
    assert!(record["data_bytes"].as_u64() > Some(1_000_000), "{record}");
    let name = record["name"].as_str().unwrap();
    // The log in `log/` is not asked for.
    assert_eq!(
        restored(c, "mine-1", name, "postgres", "SELECT count(*) FROM t"),
        "500000"
    );

    // It says which cluster it is of, and the newest mark when it was begun,
    // which the restored data carries.
    let cluster = c.system_identifier_while_running().unwrap();
    assert_eq!(record["cluster"], cluster.as_str(), "{record}");
    let mark = record["mark"].as_str().expect("a mark");
    assert!(mark <= record["completed_at"].as_str().unwrap(), "{record}");
    let carried = restored(c, "mine-1", name, AGENT_DATABASE, MARK);
    assert_eq!(carried.len(), mark.len(), "{carried}");
    assert!(carried.as_str() >= mark, "{carried} {record}");

    // Neither a repeat nor a restart takes one again.
    let sentinels = db.taken("_backup_stop_sentinel.json");
    assert_eq!(sentinels, 2);
    c.stop();
    c.start();
    c.wait_runs(2);
    let skip = db.stub.reports().len();
    db.stub
        .wait_report(skip, &[r#""id":"daily-1","state":"complete""#]);
    assert_eq!(db.wait_backup("daily-1", "complete"), daily);
    assert_eq!(db.wait_backup("mine-1", "complete"), mine);
    assert_eq!(db.taken("_backup_stop_sentinel.json"), sentinels);
    assert_eq!(db.taken("backup.json"), 2);

    // Read by the service, and left out: it is kept, and not reported.
    db.ask(&[]);
    until("no backups", c, || db.backup("daily-1").is_none());
    assert!(
        db.keys()
            .contains(&"scheduled/daily-1/backup.json".to_owned())
    );
    db.assert_says_no_secret();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_backup_that_lacks_something_is_not_complete() {
    let db = Reporting::start();
    let c = &db.c;
    db.next();
    db.ask(&[]);
    db.wait_archive("an archived log", all_archived);
    for (id, kind, dropped, reason) in [
        ("no-part", "scheduled", "part_001", "incomplete"),
        ("no-control", "scheduled", "pg_control", "incomplete"),
        (
            "no-sentinel",
            "scheduled",
            "_backup_stop_sentinel",
            "incomplete",
        ),
        ("no-log", "scheduled", "log/wal_005/", "log_missing"),
        ("no-log-2", "on_demand", "log/wal_005/", "log_missing"),
        (
            "no-copy",
            "on_demand",
            "on-demand/no-copy/wal_005/",
            "log_missing",
        ),
    ] {
        db.stub.storage(&format!("drop:{dropped}"));
        // Up to 15 seconds pass before it is read; one attempt has to end in
        // what is left, or `timed_out` is all there is to say.
        db.ask(&[(id, kind, &soon(45))]);
        let failed = db.wait_backup(id, "failed");
        assert_eq!(failed["reason"], reason, "{id}: {}", c.logs());
        assert!(failed.get("completed_at").is_none(), "{failed}");
        assert_eq!(db.taken(&format!("{id}/backup.json")), 0);
    }
    db.stub.storage("");
    db.assert_says_no_secret();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_kill_at_any_step_of_a_backup_is_made_good_by_the_next_start() {
    let db = Reporting::start();
    let c = &db.c;
    db.next();
    let mut runs = 1;
    for (n, step) in [
        "part_001",
        "pg_control",
        "_backup_stop_sentinel",
        "wal_005",
        "backup.json",
    ]
    .iter()
    .enumerate()
    {
        let id = format!("killed-{n}");
        let held = db.stub.held_uploads().len();
        // Only this backup's uploads: the archive goes on.
        let text = match *step {
            "wal_005" => format!("on-demand/{id}/wal_005"),
            "backup.json" => format!("{id}/backup.json"),
            step => step.to_owned(),
        };
        db.stub.storage(&format!("hang-put:{text}"));
        db.ask(&[(&id, "on_demand", NO_END)]);
        db.wait_held(held);
        c.kill();
        db.stub.storage("");
        c.start();
        runs += 1;
        c.wait_runs(runs);
        db.wait_backup(&id, "complete");
        assert_eq!(db.taken(&format!("{id}/backup.json")), 1, "{step}");
    }

    // Killed while a segment of the log is uploaded, before PostgreSQL records
    // it as archived: the bucket holds all of it, or, where storage keeps an
    // unfinished upload, a start of it.
    for how in ["hang-after-put", "hang-half"] {
        db.wait_archive("an archived log", all_archived);
        let name = c
            .superuser_sql("SELECT pg_walfile_name(pg_current_wal_insert_lsn())")
            .stdout
            .trim()
            .to_owned();
        let held = db.stub.held_uploads().len();
        db.stub.storage(&format!("{how}:log/wal_005/{name}"));
        assert!(
            c.superuser_sql(&format!(
                "CREATE TABLE \"{how}\" AS SELECT 1; SELECT pg_switch_wal()"
            ))
            .ok
        );
        db.wait_held(held);
        c.kill();
        db.stub.storage("");
        c.start();
        runs += 1;
        c.wait_runs(runs);
        db.wait_archive("the segment archived", all_archived);
        // What is there whole is accepted; the start of it is uploaded anew.
        let anew = usize::from(how == "hang-half");
        assert_eq!(db.taken(&format!("log/wal_005/{name}")), anew, "{how}");
        assert_eq!(
            c.logs().contains(&format!("only a start of {name}")),
            how == "hang-half",
            "{}",
            c.logs()
        );
    }
    db.assert_says_no_secret();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_backup_that_cannot_be_taken_is_retried_ended_or_failed_and_holds_nothing_up() {
    let db = Reporting::start();
    let c = &db.c;
    db.next();
    db.ask(&[]);
    db.wait_archive("an archived log", all_archived);

    // Refused: repeated, then given up.
    db.stub.storage("refuse");
    // The service's state is read every 15 seconds: the time left after that has
    // to reach the report after it, which is the first sure to say why.
    db.ask(&[("refused", "scheduled", &soon(45))]);
    until("a reason while it waits", c, || {
        db.backup("refused")
            .is_some_and(|b| b["state"] == "waiting" && b["reason"] == "storage_refused")
    });
    let failed = db.wait_backup("refused", "failed");
    assert_eq!(failed["reason"], "storage_refused");

    // Storage that hangs in the middle: the database goes on.
    db.stub.storage("hang-put:part_001");
    db.ask(&[("hung", "scheduled", NO_END)]);
    db.wait_held(0);
    db.wait_backup("hung", "running");
    let timed = std::time::Instant::now();
    assert!(
        c.superuser_sql("CREATE TABLE t (i int); SELECT count(*) FROM t")
            .ok
    );
    assert!(timed.elapsed() < Duration::from_secs(10));
    // Withdrawn: its process is ended.
    assert!(db.walg_runs());
    db.ask(&[]);
    until("no backup-push", c, || !db.walg_runs());

    // Ended at `give_up_at`, also one that hangs.
    db.ask(&[("late", "scheduled", &soon(15))]);
    let failed = db.wait_backup("late", "failed");
    assert_eq!(failed["reason"], "timed_out");
    assert!(!db.walg_runs());

    // A stop ends one that hangs.
    let held = db.stub.held_uploads().len();
    db.ask(&[("stopped", "scheduled", NO_END)]);
    db.wait_held(held);
    let took = c.stop();
    assert!(took < Duration::from_secs(30), "{took:?}");
    assert_eq!(c.exit_code(), 0, "{}", c.logs());
    db.stub.storage("");
    c.start();
    c.wait_runs(2);
    db.wait_backup("stopped", "complete");

    // With another bucket none can be had, also not the one that is there.
    db.ask_at(
        "another-bucket",
        &[
            ("stopped", "scheduled", NO_END),
            ("new", "scheduled", NO_END),
        ],
    );
    for id in ["stopped", "new"] {
        let failed = db.wait_backup(id, "failed");
        assert_eq!(failed["reason"], "location_changed");
    }
    assert!(
        !db.stub
            .storage_requests()
            .iter()
            .any(|r| r.contains("another-bucket"))
    );
    db.assert_says_no_secret();
}

/// The bucket of the restored database; `BUCKET` is the source's.
const RESTORED: &str = "restored-backup";

const RESTORE: &str = "0d9b7f52-3c1e-4a86-b7d4-91e2c5a8f630";

/// What a source database holds, and what was taken of it.
struct Source {
    db: Reporting,
    /// A time between the rows 'two' and 'three'.
    between: String,
    /// The bucket of the database that is restored next.
    target: String,
}

/// The `restore` of a desired state.
struct Wanted<'a> {
    id: &'a str,
    from: &'a str,
    backup: (&'a str, &'a str),
    until: Option<&'a str>,
    give_up_at: String,
}

impl Wanted<'_> {
    fn of<'a>(backup: (&'a str, &'a str), until: Option<&'a str>) -> Wanted<'a> {
        Wanted {
            id: RESTORE,
            from: BUCKET,
            backup,
            until,
            give_up_at: NO_END.to_owned(),
        }
    }
}

const DAILY: (&str, &str) = ("daily-1", "scheduled");
const MINE: (&str, &str) = ("mine-1", "on_demand");

/// The rows of the source, in order, as `ROWS` reads them.
const ROWS: &str = "SELECT string_agg(v, ',' ORDER BY v COLLATE \"C\") FROM t";

impl Source {
    /// A database with the rows `one` before its backups and `two` and `three`
    /// after them, stopped, with all its log archived.
    fn make() -> Source {
        Source::make_with(|_| {})
    }

    /// As `make`, with what `setup` puts in before the backups.
    fn make_with(setup: impl FnOnce(&Container)) -> Source {
        let db = Reporting::start();
        let c = &db.c;
        db.next();
        // More than a new database gets on its own, which the recovery needs.
        assert!(c.agent(&["apply-parameters", "-"], Some("{}")).ok);
        db.stub.desire(&format!(
            r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{"max_connections":300,"max_locks_per_transaction":256}},"backup_location":{{"endpoint":"{STORAGE}","region":"r1","bucket":"{BUCKET}"}}}}"#,
            major()
        ));
        until("the parameters wait", c, || {
            status(c)["pending_restart"]
                .as_array()
                .is_some_and(|p| p.len() == 2)
        });
        c.stop();
        c.start();
        c.wait_runs(2);
        assert!(
            c.superuser_sql("CREATE TABLE t (v text); INSERT INTO t VALUES ('one')")
                .ok
        );
        setup(c);
        db.stub.desire(&format!(
            r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{"max_connections":300,"max_locks_per_transaction":256}},"backup_location":{{"endpoint":"{STORAGE}","region":"r1","bucket":"{BUCKET}"}},"backups":{}}}"#,
            major(),
            asked(&[(DAILY.0, DAILY.1, NO_END), (MINE.0, MINE.1, NO_END)])
        ));
        db.wait_backup(DAILY.0, "complete");
        db.wait_backup(MINE.0, "complete");
        assert!(c.superuser_sql("INSERT INTO t VALUES ('two')").ok);
        std::thread::sleep(Duration::from_secs(2));
        let between = format_utc(SystemTime::now());
        std::thread::sleep(Duration::from_secs(2));
        assert!(
            c.superuser_sql("INSERT INTO t VALUES ('three'); SELECT pg_switch_wal()")
                .ok
        );
        c.stop();
        let target = RESTORED.to_owned();
        Source {
            db,
            between,
            target,
        }
    }

    /// The writes the source's bucket has had.
    fn writes(&self) -> usize {
        self.db
            .stub
            .storage_requests()
            .iter()
            .filter(|r| {
                (r.starts_with("PUT ") || r.starts_with("POST "))
                    && r.contains(&format!("/{BUCKET}/"))
            })
            .count()
    }

    fn desire(&self, wanted: &Wanted) {
        let until = wanted
            .until
            .map_or_else(String::new, |u| format!(r#","until":"{u}""#));
        self.db.stub.desire(&format!(
            r#"{{"engine":"postgresql","engine_version":"{major}","parameters":{{"max_connections":50}},"admin":{{"user":"admin","password_version":"2","password_verifier":"{HASH_B}"}},"backup_location":{{"endpoint":"{STORAGE}","region":"r1","bucket":"{target}"}},"restore":{{"id":"{id}","from":{{"endpoint":"{STORAGE}","region":"r1","bucket":"{from}"}},"backup":{{"id":"{backup}","kind":"{kind}"}},"give_up_at":"{give_up_at}"{until}}}}}"#,
            major = major(),
            target = self.target,
            id = wanted.id,
            from = wanted.from,
            backup = wanted.backup.0,
            kind = wanted.backup.1,
            give_up_at = wanted.give_up_at,
        ));
    }

    /// A new database in the source's place, which is to be restored.
    fn restore(&mut self, wanted: &Wanted, env: &[(&str, &str)]) {
        self.desire(wanted);
        self.db.c = Container::launch(
            &Options {
                config: r#"{"service":{"endpoint":"https://stub:8443","metadata_endpoint":"http://stub:8080"}}"#,
                env,
            },
            &self.db.stub.agent_args(),
            Some(&self_signed()),
        );
    }

    /// The `restore` of the last report.
    fn report(&self) -> Option<Value> {
        let report = self.db.stub.reports().pop()?;
        serde_json::from_str::<Value>(&report)
            .unwrap()
            .get("restore")
            .cloned()
    }

    fn wait_restore(&self, what: &str, holds: impl Fn(&Value) -> bool) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(240);
        loop {
            if let Some(restore) = self.report().filter(&holds) {
                return restore;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no report of {what}: {:?}\n{:#?}\n{}",
                self.db.stub.reports().pop(),
                self.db.stub.storage_requests(),
                self.db.c.logs()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn wait_complete(&self) {
        let done = self.wait_restore("a complete restore", |r| r["state"] == "complete");
        assert_eq!(done["id"], RESTORE);
        assert!(done.get("reason").is_none(), "{done}");
        self.db.c.wait_runs(1);
    }

    fn rows(&self) -> String {
        let out = self.db.c.superuser_sql(ROWS);
        assert!(out.ok, "{}", out.stderr);
        out.stdout.trim().to_owned()
    }

    fn has_data(&self) -> bool {
        let data = format!("/var/lib/postgresql/{}/data", major());
        docker(&["exec", &self.db.c.name, "test", "-e", &data]).ok
    }

    /// Whether anything listens on the engine's port.
    fn listens(&self) -> bool {
        let out = docker(&[
            "exec",
            &self.db.c.name,
            "cat",
            "/proc/net/tcp",
            "/proc/net/tcp6",
        ]);
        assert!(out.ok, "{}", out.stderr);
        out.stdout.lines().any(|line| {
            let mut words = line.split_whitespace().skip(1);
            words.next().is_some_and(|a| a.ends_with(":1538")) && words.nth(1) == Some("0A")
        })
    }

    /// The restored database is a database of its own.
    fn check_is_its_own(&self) {
        let c = &self.db.c;
        until("the password is set", c, || {
            c.admin_sql(PASSWORD_B, "SELECT 1").ok
        });
        assert!(!c.admin_sql(PASSWORD_A, "SELECT 1").ok);
        assert_eq!(shown(c, "max_connections"), "50");
        assert_eq!(shown(c, "listen_addresses"), "*");
        assert_eq!(shown(c, "restore_command"), "");
        self.db.wait_archive("an archive of its own", all_archived);
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_restore_to_a_point_in_time_gives_the_rows_of_that_time_and_a_database_of_its_own() {
    let mut source = Source::make();
    let written = source.writes();
    let between = source.between.clone();
    // Stopped in the middle, where the engine is in recovery.
    source.restore(
        &Wanted::of(DAILY, Some(&between)),
        &[("ORIGIN_DB_AGENT_PAUSE_AT", "restore-recovered")],
    );
    source.db.c.wait_step("restore-recovered");
    assert!(!source.listens());
    assert!(!source.has_data());
    let recovering = source.wait_restore("recovering", |r| r["state"] == "recovering");
    assert!(recovering["progress_at"].is_string(), "{recovering}");
    let last = source.db.stub.reports().pop().unwrap();
    assert!(
        last.contains(r#""state":"starting","health":"unavailable""#),
        "{last}"
    );
    assert!(!last.contains("admin_password_version"), "{last}");
    assert!(
        docker(&[
            "exec",
            &source.db.c.name,
            "touch",
            "/tmp/origin-agent-resume"
        ])
        .ok
    );
    source.wait_complete();
    assert_eq!(source.rows(), "one,two");
    source.check_is_its_own();
    assert_eq!(source.writes(), written, "the source was written to");

    // Complete also after a restart, which does not restore again.
    let c = &source.db.c;
    assert!(c.superuser_sql("INSERT INTO t VALUES ('own')").ok);
    c.stop();
    let skip = source.db.stub.reports().len();
    c.start();
    c.wait_runs(2);
    source
        .db
        .stub
        .wait_report(skip, &[r#""state":"complete""#, r#""health":"healthy""#]);
    assert_eq!(source.rows(), "one,own,two");

    // Another restore's id: not this database's, and nothing is touched.
    let mut other = Wanted::of(MINE, None);
    other.id = "7a1f3f0e-9b1c-4c43-8f0a-2a3b4c5d6e7f";
    source.desire(&other);
    until("no restore is reported", c, || source.report().is_none());
    let last = source.db.stub.reports().pop().unwrap();
    assert!(last.contains(r#""health":"degraded""#), "{last}");
    assert_eq!(source.rows(), "one,own,two");

    // The restored database is backed up and restored in turn, on the timeline
    // its own restore began.
    source.db.stub.desire(&format!(
        r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}},"backups":{}}}"#,
        major(),
        asked(&[("again-1", "on_demand", NO_END)])
    ));
    source.db.wait_backup("again-1", "complete");
    c.stop();
    let mut again = Wanted::of(("again-1", "on_demand"), None);
    again.from = RESTORED;
    again.id = "9f7c2b8a-6d5e-4f3a-9c1b-0a9b8c7d6e5f";
    source.desire(&again);
    let desired = format!(
        r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}},"restore":{{"id":"{}","from":{{"endpoint":"{STORAGE}","region":"r1","bucket":"{RESTORED}"}},"backup":{{"id":"again-1","kind":"on_demand"}},"give_up_at":"{NO_END}"}}}}"#,
        major(),
        again.id
    );
    source.db.stub.desire(&desired);
    source.db.c = Container::launch(
        &Options {
            config: r#"{"service":{"endpoint":"https://stub:8443","metadata_endpoint":"http://stub:8080"}}"#,
            env: &[],
        },
        &source.db.stub.agent_args(),
        Some(&self_signed()),
    );
    source.db.c.wait_runs(1);
    assert_eq!(source.rows(), "one,own,two");
    source.db.assert_says_no_secret();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn an_on_demand_backup_is_restored_from_its_own_prefix_alone() {
    let mut source = Source::make();
    let emptied = source.db.stub.python(
        "import os, sys\n\
         d = '/tmp/s3/' + sys.argv[1] + '/'\n\
         for n in os.listdir(d):\n\
         \x20   if n.startswith('log%2F'): os.remove(d + n)",
        &[BUCKET],
    );
    assert!(emptied.ok, "{}", emptied.stderr);
    source.restore(&Wanted::of(MINE, None), &[]);
    source.wait_complete();
    assert_eq!(source.rows(), "one");
    source.check_is_its_own();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_storage_outage_during_a_recovery_is_not_the_end_of_the_log() {
    let mut source = Source::make();
    source.db.stub.storage("fail-get:log/wal_005");
    // To the end of the backup: an end of the log before it would fail.
    source.restore(&Wanted::of(DAILY, None), &[]);
    let waits = |r: &Value| r["state"] == "recovering" && r["reason"] == "storage_unreachable";
    source.wait_restore("an outage", waits);
    std::thread::sleep(Duration::from_secs(20));
    source.wait_restore("still an outage", waits);
    assert!(!source.has_data());
    assert!(!source.listens());

    // A stop ends a fetch that waits, and the next start goes on.
    let took = source.db.c.stop();
    assert!(took < Duration::from_secs(20), "{took:?}");
    assert_eq!(source.db.c.exit_code(), 0, "{}", source.db.c.logs());
    source.db.stub.storage("");
    source.db.c.start();
    source.wait_complete();
    assert_eq!(source.rows(), "one");
    source.db.assert_says_no_secret();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_gap_in_the_log_is_never_passed_over() {
    let mut source = Source::make();
    let between = source.between.clone();
    // Removes of the source's log what `gone` picks, by the segment's name and
    // those of the backup's first and last.
    let remove = |source: &Source, gone: &str| {
        let removed = source.db.stub.python(
            "import json, os, sys\n\
             d = '/tmp/s3/' + sys.argv[1] + '/'\n\
             r = json.load(open(d + 'scheduled%2Fdaily-1%2Fbackup.json'))\n\
             first, last = r['log_from'], r['log_to']\n\
             log = {n: n[len('log%2Fwal_005%2F'):][:24] for n in os.listdir(d)\n\
             \x20   if n.startswith('log%2Fwal_005%2F') and '.history' not in n}\n\
             gone = [n for n, s in log.items() if eval(sys.argv[2])]\n\
             assert gone and len(gone) < len(log), (first, last, sorted(log))\n\
             for n in gone: os.remove(d + n)",
            &[BUCKET, gone],
        );
        assert!(removed.ok, "{}", removed.stderr);
    };
    let fails = |source: &mut Source| {
        source.restore(&Wanted::of(DAILY, Some(&between)), &[]);
        let failed = source.wait_restore("a gap", |r| r["state"] == "failed");
        assert_eq!(
            failed["reason"],
            "target_unreachable",
            "{}",
            source.db.c.logs()
        );
        assert!(!source.has_data());
        assert!(!source.listens());
        source.db.c.stop();
    };

    // Behind the backup's end, with more of the log after it.
    remove(&source, "int(s, 16) == int(last, 16) + 1");
    fails(&mut source);

    // At the backup's start, where the log expires first.
    remove(&source, "s <= first");
    source.target = "restored-start".to_owned();
    fails(&mut source);

    // Without `until` it is the backup that lacks its log, which is retried.
    source.target = "restored-whole".to_owned();
    source.restore(&Wanted::of(DAILY, None), &[]);
    source.wait_restore("a missing log", |r| {
        r["state"] == "recovering" && r["reason"] == "log_missing"
    });
    assert!(!source.has_data());
    assert!(!source.listens());
    source.db.assert_says_no_secret();
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_kill_at_any_step_of_a_restore_is_made_good_by_the_next_start() {
    let mut source = Source::make();
    let between = source.between.clone();
    for step in [
        "restore-check",
        "restore-fetch",
        "restore-fetched",
        "restore-recover",
        "restore-recovered",
        "restore-own",
        "restore-commit",
        "restore-committed",
        "extensions",
    ] {
        // A database of its own each time: one that has run is not restored.
        source.target = format!("restored-{step}");
        source.restore(
            &Wanted::of(DAILY, Some(&between)),
            &[("ORIGIN_DB_AGENT_PAUSE_AT", step)],
        );
        let c = &source.db.c;
        c.wait_step(step);
        // Seen while the agent is held here: a small fetch is over before the
        // next report may be sent.
        if step == "restore-fetch" {
            source.wait_restore("fetching", |r| r["state"] == "fetching");
        }
        c.kill();
        c.start();
        assert!(docker(&["exec", &c.name, "touch", "/tmp/origin-agent-resume"]).ok);
        c.wait_runs(1);
        assert_eq!(source.rows(), "one,two", "{step}");
        until("the password is set", c, || {
            c.admin_sql(PASSWORD_B, "SELECT 1").ok
        });
        assert!(!c.admin_sql(PASSWORD_A, "SELECT 1").ok, "{step}");
        let skip = source.db.stub.reports().len();
        source
            .db
            .stub
            .wait_report(skip, &[r#""state":"complete""#, r#""health":"healthy""#]);
        c.stop();
    }
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_restore_that_cannot_be_made_fails_and_nothing_takes_its_place() {
    let mut source = Source::make();
    let later = soon(3600);
    let cases: [(Wanted, &str); 4] = [
        (Wanted::of(("none-1", "scheduled"), None), "backup_missing"),
        (Wanted::of(("daily-1", "weekly"), None), "unsupported"),
        // Before the backup ended, and after the end of the log.
        (
            Wanted::of(DAILY, Some("2020-01-01T00:00:00Z")),
            "target_unreachable",
        ),
        (Wanted::of(DAILY, Some(&later)), "target_unreachable"),
    ];
    for (wanted, reason) in cases {
        source.restore(&wanted, &[]);
        let failed = source.wait_restore(reason, |r| r["state"] == "failed");
        assert_eq!(failed["reason"], reason, "{}", source.db.c.logs());
        let last = source.db.stub.reports().pop().unwrap();
        assert!(last.contains(r#""state":"stopped""#), "{last}");
        assert!(!source.has_data());
        assert!(!source.listens());
        assert!(!source.db.c.logs().contains("step=initdb"));
        assert!(source.db.c.stop() < Duration::from_secs(10));
        assert_eq!(source.db.c.exit_code(), 0, "{}", source.db.c.logs());
    }

    // Storage that hangs ends at `give_up_at`, and holds up no report and no stop.
    source.db.stub.storage("fail-get:basebackups_005");
    let mut wanted = Wanted::of(DAILY, None);
    wanted.give_up_at = soon(30);
    source.restore(&wanted, &[]);
    let failed = source.wait_restore("given up", |r| r["state"] == "failed");
    assert_eq!(failed["reason"], "storage_unreachable", "{failed}");
    source.db.stub.storage("");

    // Failed for good: not tried again by the next start, although it could be
    // made now and there is time for it.
    source.db.c.stop();
    wanted.give_up_at = NO_END.to_owned();
    source.desire(&wanted);
    let skip = source.db.stub.reports().len();
    source.db.c.start();
    source.db.stub.wait_report(
        skip,
        &[r#""state":"failed""#, r#""reason":"storage_unreachable""#],
    );
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(source.report().unwrap()["state"], "failed");
    assert!(!source.has_data());

    // A backup of another engine's version, and one that does not fit.
    for (field, value, reason) in [
        ("engine_version", "'17'", "wrong_engine"),
        ("data_bytes", "10**18", "volume_too_small"),
    ] {
        let changed = source.db.stub.python(
            "import json, sys\n\
             p = '/tmp/s3/' + sys.argv[1] + '/scheduled%2Fdaily-1%2Fbackup.json'\n\
             r = json.load(open(p))\n\
             kept = dict(r)\n\
             r[sys.argv[2]] = eval(sys.argv[3])\n\
             json.dump(r, open(p, 'w'))\n\
             print(json.dumps(kept))",
            &[BUCKET, field, value],
        );
        assert!(changed.ok, "{}", changed.stderr);
        source.restore(&Wanted::of(DAILY, None), &[]);
        let failed = source.wait_restore(reason, |r| r["state"] == "failed");
        assert_eq!(failed["reason"], reason, "{}", source.db.c.logs());
        assert!(!source.has_data());
        let restored = source.db.stub.python(
            "import sys\n\
             open('/tmp/s3/' + sys.argv[1] + '/scheduled%2Fdaily-1%2Fbackup.json', 'w').write(sys.argv[2])",
            &[BUCKET, changed.stdout.trim()],
        );
        assert!(restored.ok, "{}", restored.stderr);
    }

    // A database whose own log holds something is missing its data.
    let made = source.db.stub.python(
        "import os, sys\n\
         d = '/tmp/s3/' + sys.argv[1]\n\
         os.makedirs(d, exist_ok=True)\n\
         open(d + '/log%2Fwal_005%2F000000010000000000000001.lz4', 'w').close()",
        &[RESTORED],
    );
    assert!(made.ok, "{}", made.stderr);
    source.restore(&Wanted::of(DAILY, None), &[]);
    let failed = source.wait_restore("data missing", |r| r["state"] == "failed");
    assert_eq!(failed["reason"], "data_missing");
    assert!(!source.has_data());
    source.db.assert_says_no_secret();
}

const TEST: &str = "b3f1c6a4-58d2-4e07-9a1b-6c0e7d2f4938";

impl Source {
    /// A new instance that is to test what is `wanted`. Returns how many
    /// reports and certificate requests there were before it.
    fn test(&mut self, wanted: &Wanted, env: &[(&str, &str)]) -> (usize, usize) {
        let until = wanted
            .until
            .map_or_else(String::new, |u| format!(r#","until":"{u}""#));
        // All that a test is not to use beside what it is to.
        self.db.stub.desire(&format!(
            r#"{{"engine":"postgresql","engine_version":"{major}","parameters":{{"max_connections":50}},"admin":{{"user":"admin","password_version":"2","password_verifier":"{HASH_B}"}},"backup_location":{{"endpoint":"{STORAGE}","region":"r1","bucket":"{target}"}},"backups":{backups},"restore_test":{{"id":"{TEST}","from":{{"endpoint":"{STORAGE}","region":"r1","bucket":"{from}"}},"backup":{{"id":"{backup}","kind":"{kind}"}},"give_up_at":"{give_up_at}"{until}}}}}"#,
            major = major(),
            target = self.target,
            backups = asked(&[("never-1", "on_demand", NO_END)]),
            from = wanted.from,
            backup = wanted.backup.0,
            kind = wanted.backup.1,
            give_up_at = wanted.give_up_at,
        ));
        let before = (
            self.db.stub.reports().len(),
            self.db.stub.signing_requests().len(),
        );
        self.db.c = Container::launch(
            &Options {
                config: &format!(
                    r#"{{"admin":{{"password_hash":"{HASH_A}"}},"service":{{"endpoint":"https://stub:8443","metadata_endpoint":"http://stub:8080"}}}}"#
                ),
                env,
            },
            &self.db.stub.agent_args(),
            None,
        );
        before
    }

    /// The `restore_test` of the verdict.
    fn verdict(&self) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(400);
        loop {
            let last = self.db.stub.reports().pop();
            if let Some(test) = last
                .map(|r| serde_json::from_str::<Value>(&r).unwrap()["restore_test"].clone())
                .filter(|t| t["state"] == "passed" || t["state"] == "failed")
            {
                return test;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no verdict: {:?}\n{}",
                self.db.stub.reports().pop(),
                self.db.c.logs()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Every report of the test says of it what it may, and nothing else, and
    /// the test used nothing it is not to use.
    fn check_test_said_and_did_nothing_else(&self, before: (usize, usize), written: usize) {
        let reports = self.db.stub.reports();
        for report in &reports[before.0..] {
            let value: Value = serde_json::from_str(report).unwrap();
            let keys: Vec<&str> = value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, ["health", "restore_test", "state"], "{report}");
            assert_eq!(value["health"], "unavailable", "{report}");
            let done = ["passed", "failed"]
                .iter()
                .any(|s| value["restore_test"]["state"] == *s);
            assert!(
                value["state"] == "stopped" || (value["state"] == "starting" && !done),
                "{report}"
            );
        }
        assert_eq!(self.db.stub.signing_requests().len(), before.1);
        assert_eq!(self.writes(), written, "the source was written to");
        assert!(
            !self
                .db
                .stub
                .storage_requests()
                .iter()
                .any(|r| r.contains(&format!("/{}/", self.target)))
        );
        assert!(!self.has_data());
        assert!(!self.listens());
        let logs = self.db.c.logs();
        assert!(!logs.contains("step=initdb"), "{logs}");
        assert!(!logs.contains("the engine runs"), "{logs}");
        assert_holds_nothing_of_the_engines(&logs);
    }

    /// The `restore_test` of the last report.
    fn test_report(&self) -> Option<Value> {
        let report = self.db.stub.reports().pop()?;
        serde_json::from_str::<Value>(&report)
            .unwrap()
            .get("restore_test")
            .cloned()
    }

    fn wait_test(&self, what: &str, holds: impl Fn(&Value) -> bool) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(test) = self.test_report().filter(&holds) {
                return test;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no report of {what}: {:?}\n{}",
                self.db.stub.reports().pop(),
                self.db.c.logs()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// A file of the volume, as it is below the data root.
    fn on_volume(&self, file: &str) -> bool {
        let path = format!("/var/lib/postgresql/{file}");
        docker(&["exec", &self.db.c.name, "test", "-e", &path]).ok
    }

    /// Whether a process of the engine, or one of the tests', runs.
    fn runs_process(&self, name: &str) -> bool {
        let out = docker(&["exec", &self.db.c.name, "sh", "-c", "cat /proc/[0-9]*/comm"]);
        out.stdout.lines().any(|line| line == name)
    }

    fn resume(&self) {
        assert!(docker(&["exec", &self.db.c.name, "touch", "/tmp/origin-agent-resume"]).ok);
    }

    /// Runs `script` as the engine's user, `$d` being the restored data.
    fn tamper(&self, script: &str) {
        let script = format!(
            "set -e\nd=/var/lib/postgresql/{major}/restore/data\nbin=/usr/lib/postgresql/{major}/bin\n{script}",
            major = major()
        );
        let out = docker_stdin(
            &["exec", "-i", "-u", "postgres", &self.db.c.name, "sh"],
            Some(&script),
        );
        assert!(out.ok, "{}", out.stderr);
    }

    /// Changes the `backup.json` of the daily backup, and returns what it was.
    fn change_record(&self, change: &str) -> String {
        let out = self.db.stub.python(
            "import json, sys\n\
             p = '/tmp/s3/' + sys.argv[1] + '/scheduled%2Fdaily-1%2Fbackup.json'\n\
             r = json.load(open(p))\n\
             print(json.dumps(r))\n\
             exec(sys.argv[2])\n\
             json.dump(r, open(p, 'w'))",
            &[BUCKET, change],
        );
        assert!(out.ok, "{}", out.stderr);
        out.stdout.trim().to_owned()
    }
}

/// Names and values of the data, which are in no report and no log.
const KNOWN: &[&str] = &["whispered_table", "whispering_role", "hush-4711"];

fn known(c: &Container) {
    run(
        c,
        "postgres",
        "CREATE ROLE whispering_role;
         CREATE TABLE whispered_table AS SELECT 'hush-4711' AS v;
         ALTER TABLE whispered_table OWNER TO whispering_role;",
    );
}

/// No line of an engine's log, which starts with a time, its zone and the
/// process, is in the container's output, and no name or value of the data.
fn assert_holds_nothing_of_the_engines(logs: &str) {
    for said in [
        " LOG:  ",
        " WARNING:  ",
        " ERROR:  ",
        " FATAL:  ",
        " PANIC:  ",
    ] {
        assert!(!logs.contains(said), "{said}: {logs}");
    }
    for name in KNOWN {
        assert!(!logs.contains(name), "{name}: {logs}");
    }
}

fn run(c: &Container, database: &str, sql: &str) {
    // What the setup stores for the role is not to end the setup.
    let out = c.superuser_sql(&format!(
        "\\c {database}\nSET statement_timeout = 0;\n{sql}"
    ));
    assert!(out.ok, "{sql}: {}", out.stderr);
}

/// Functions of the data where the checks could call them: each one raises in
/// an engine that archives nothing, as in a test.
fn booby_trap(c: &Container) {
    run(
        c,
        "trap",
        "CREATE FUNCTION public.ran() RETURNS void LANGUAGE plpgsql AS $$
         BEGIN
           IF current_setting('archive_mode') = 'off' THEN RAISE 'code of the data ran'; END IF;
         END $$;
         -- Better matches than the ones in pg_catalog.
         CREATE FUNCTION public.format(text, text) RETURNS text LANGUAGE plpgsql AS $$
         BEGIN PERFORM public.ran(); RETURN pg_catalog.format($1, $2); END $$;
         CREATE FUNCTION public.format(text, name, name) RETURNS text LANGUAGE plpgsql AS $$
         BEGIN PERFORM public.ran(); RETURN pg_catalog.format($1, $2, $3); END $$;
         CREATE FUNCTION public.pg_relation_filepath(oid) RETURNS text LANGUAGE plpgsql AS $$
         BEGIN PERFORM public.ran(); RETURN pg_catalog.pg_relation_filepath($1::regclass); END $$;
         -- Harmless while the indexes are made, which the planner then runs.
         CREATE FUNCTION public.folded(int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS $$
         BEGIN RETURN $1; END $$;
         CREATE TABLE trapped AS SELECT 1 AS v;
         CREATE MATERIALIZED VIEW trapped_view AS SELECT 1 AS v;
         CREATE INDEX ON trapped ((v + public.folded(1)));
         CREATE INDEX ON trapped (v) WHERE public.folded(1) = 1;
         CREATE INDEX ON trapped_view ((v + public.folded(1)));
         CREATE INDEX ON trapped_view (v) WHERE public.folded(1) = 1;
         CREATE OR REPLACE FUNCTION public.folded(int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS $$
         BEGIN PERFORM public.ran(); RETURN $1; END $$;",
    );
    // One that holds its table for itself, and makes the checks end it.
    run(
        c,
        "trap",
        "BEGIN; CREATE TABLE held (v int); PREPARE TRANSACTION 'held';",
    );
}

/// What would run something of the data's in a test, or be taken for damage.
fn awkward(c: &Container) {
    known(c);
    alter_system(c, &["max_prepared_transactions = 10"]);
    c.stop();
    c.start();
    c.wait_runs(3);
    // Names may hold what separates the fields and rows of an answer.
    run(c, "postgres", r#"CREATE DATABASE U&"odd\001E\001Fname""#);
    for database in ["trap", "closed", "gone", "\"a=b c\""] {
        run(c, "postgres", &format!("CREATE DATABASE {database}"));
    }
    run(
        c,
        r"'dbname=\'a=b c\''",
        "CREATE TABLE \"od'd \"\"name\" (v text); INSERT INTO \"od'd \"\"name\" VALUES (repeat('x', 100000))",
    );
    run(c, "closed", "CREATE TABLE kept AS SELECT 1 AS v");
    run(
        c,
        "trap",
        "CREATE TABLE parted (v int) PARTITION BY RANGE (v);
         CREATE TABLE part PARTITION OF parted FOR VALUES FROM (0) TO (10);
         CREATE UNLOGGED TABLE unlogged (v serial);
         CREATE MATERIALIZED VIEW empty AS SELECT 1 AS v WITH NO DATA;
         CREATE VIEW seen AS SELECT 1 AS v;
         CREATE FOREIGN DATA WRAPPER nothing;
         CREATE SERVER nowhere FOREIGN DATA WRAPPER nothing;
         CREATE FOREIGN TABLE away (v int) SERVER nowhere;
         CREATE SUBSCRIPTION calls CONNECTION 'host=stub port=9999 dbname=x' PUBLICATION p WITH (connect = false);
         ALTER SUBSCRIPTION calls ENABLE;",
    );
    run(
        c,
        "trap",
        r#"CREATE TABLE U&"odd\001E\001Fname" (v int);
           CREATE TABLE bare ();
           INSERT INTO bare DEFAULT VALUES;"#,
    );
    booby_trap(c);
    // Healthy, and too large to be written out in some forms: a value as text,
    // and a row as a whole, with a type that has no binary form.
    run(
        c,
        "trap",
        "CREATE TABLE large (v bytea);
         INSERT INTO large SELECT convert_to(repeat('x', 600000000), 'UTF8');
         CREATE TABLE wide (a bytea, b bytea, c aclitem[]);
         INSERT INTO wide SELECT v, v, '{postgres=r/postgres}' FROM large;",
    );
    // Lets no one in where the engine archives nothing, as in a test.
    run(
        c,
        "trap",
        "CREATE FUNCTION refuse() RETURNS event_trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF current_setting('archive_mode') = 'off' THEN RAISE 'the login trigger ran'; END IF;
         END $$;
         CREATE EVENT TRIGGER refuse ON login EXECUTE FUNCTION refuse();
         ALTER EVENT TRIGGER refuse ENABLE ALWAYS;",
    );
    run(
        c,
        "postgres",
        "ALTER ROLE postgres IN DATABASE trap SET statement_timeout = '1ms';
         ALTER DATABASE trap SET statement_timeout = '1ms';
         ALTER DATABASE origin_agent SET default_transaction_read_only = on;
         ALTER DATABASE closed ALLOW_CONNECTIONS false;",
    );
    // As an interrupted DROP DATABASE leaves it, its files already gone.
    let oid = c.superuser_sql(
        "SET statement_timeout = 0; SELECT oid FROM pg_database WHERE datname = 'gone'",
    );
    run(
        c,
        "postgres",
        "UPDATE pg_database SET datconnlimit = -2 WHERE datname = 'gone'",
    );
    let files = format!(
        "/var/lib/postgresql/{}/data/base/{}",
        major(),
        oid.stdout.trim()
    );
    // Nothing of it is left to be written out.
    run(c, "postgres", "CHECKPOINT");
    assert!(docker(&["exec", &c.name, "rm", "-rf", &files]).ok);
    // A temporary table of a session that stays open through the backups.
    let psql = format!("/usr/lib/postgresql/{}/bin/psql", major());
    assert!(
        docker(&[
            "exec",
            "-d",
            "-u",
            "postgres",
            &c.name,
            &psql,
            "-h",
            "/run/postgresql",
            "-d",
            "postgres",
            "-c",
            "SET statement_timeout = 0",
            "-c",
            "CREATE TEMP TABLE passing AS SELECT 1 AS v",
            "-c",
            "SELECT pg_sleep(600)",
        ])
        .ok
    );
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_restore_test_of_a_good_backup_passes_and_runs_nothing_of_it() {
    let mut source = Source::make_with(awkward);
    let written = source.writes();
    let between = source.between.clone();

    // To a point in time, stopped where the engine holds the recovered data.
    let before = source.test(
        &Wanted::of(DAILY, Some(&between)),
        &[("ORIGIN_DB_AGENT_PAUSE_AT", "restore-recovered")],
    );
    source.db.c.wait_step("restore-recovered");
    assert!(!source.listens());
    let psql = format!("/usr/lib/postgresql/{}/bin/psql", major());
    let running = docker(&[
        "exec",
        "-u",
        "postgres",
        &source.db.c.name,
        &psql,
        "-h",
        "/run/postgresql/restore",
        "-d",
        "postgres",
        "-Atc",
        "SET statement_timeout = 0; SHOW autovacuum; SHOW listen_addresses; SHOW archive_mode; \
         SELECT count(*) FROM pg_stat_activity WHERE backend_type LIKE 'autovacuum%' OR backend_type LIKE 'logical%'",
    ]);
    assert!(running.ok, "{}", running.stderr);
    assert_eq!(running.stdout, "SET\noff\n\noff\n0\n");
    source.resume();
    let verdict = source.verdict();
    assert_eq!(
        verdict["state"],
        "passed",
        "{verdict}\n{}",
        source.db.c.logs()
    );
    assert_eq!(verdict["id"], TEST);
    for field in [
        "started_at",
        "progress_at",
        "recovered_at",
        "completed_at",
        "data_until",
    ] {
        assert!(verdict[field].is_string(), "{field}: {verdict}");
    }
    assert!(verdict["data_until"].as_str().unwrap() <= between.as_str());
    assert!(verdict["data_bytes"].as_u64().unwrap() > 1 << 20);
    assert!(verdict.get("reason").is_none(), "{verdict}");
    source.check_test_said_and_did_nothing_else(before, written);
    let logs = source.db.c.logs();
    for name in [
        "od'd",
        "a=b c",
        "parted",
        "trapped",
        "the login trigger ran",
        "code of the data ran",
    ] {
        assert!(!logs.contains(name), "{name}: {logs}");
    }

    // The same verdict after a restart, and no engine.
    source.db.c.stop();
    let skip = source.db.stub.reports().len();
    let starts = source.db.c.logs().matches("step=restore-recover\n").count();
    source.db.c.start();
    let again = format!(r#""completed_at":{}"#, verdict["completed_at"]);
    source
        .db
        .stub
        .wait_report(skip, &[r#""state":"stopped""#, &again]);
    assert_eq!(source.verdict(), verdict);
    assert_eq!(
        source.db.c.logs().matches("step=restore-recover\n").count(),
        starts
    );
    assert!(source.db.c.stop() < Duration::from_secs(10));
    assert_eq!(source.db.c.exit_code(), 0, "{}", source.db.c.logs());

    // To the end of an on-demand backup.
    let before = source.test(&Wanted::of(MINE, None), &[]);
    let verdict = source.verdict();
    assert_eq!(
        verdict["state"],
        "passed",
        "{verdict}\n{}",
        source.db.c.logs()
    );
    source.check_test_said_and_did_nothing_else(before, written);
    source.db.c.stop();

    // A backup from before the agent recorded the cluster and the mark.
    source.change_record("del r['cluster'], r['mark']");
    let before = source.test(&Wanted::of(DAILY, None), &[]);
    let verdict = source.verdict();
    assert_eq!(
        verdict["state"],
        "passed",
        "{verdict}\n{}",
        source.db.c.logs()
    );
    source.check_test_said_and_did_nothing_else(before, written);
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_restore_test_fails_for_what_is_wrong_with_the_backup() {
    // A table of more than one segment file: one row to a page.
    let mut source = Source::make_with(|c| {
        known(c);
        run(
            c,
            "postgres",
            "CREATE TABLE big (v text) WITH (fillfactor = 10);
             ALTER TABLE big ALTER v SET STORAGE PLAIN;
             INSERT INTO big SELECT repeat('x', 1000) FROM generate_series(1, 135000);",
        );
    });
    let file = |table: &str| {
        let out = source.db.c.superuser_sql(&format!(
            "SET statement_timeout = 0; SELECT pg_relation_filepath('{table}')"
        ));
        assert!(out.ok, "{}", out.stderr);
        out.stdout.trim().to_owned()
    };
    // The source is stopped: the paths are asked of it once more.
    source.db.c.start();
    source.db.c.wait_runs(3);
    let (t, big) = (file("t"), file("big"));
    source.db.c.stop();
    let written = source.writes();

    let later = soon(3600);
    // What is done while the test is held at a step, and what it then says.
    let segment = format!("rm \"$d/{big}.1\"");
    let relation = format!("rm \"$d/{t}\"");
    let page =
        format!("printf damaged | dd of=\"$d/{big}\" bs=1 seek=4000 conv=notrunc status=none");
    let empty = "rm -rf \"$d\"/*\n$bin/initdb -D \"$d\" -U postgres >/dev/null";
    let cases: [(&str, &str, &str); 4] = [
        ("restore-fetched", &segment, "files_missing"),
        ("restore-test-check", &relation, "files_missing"),
        ("restore-test-check", &page, "data_damaged"),
        ("restore-test-check", empty, "wrong_data"),
    ];
    for (step, script, reason) in cases {
        let before = source.test(
            &Wanted::of(DAILY, None),
            &[("ORIGIN_DB_AGENT_PAUSE_AT", step)],
        );
        source.db.c.wait_step(step);
        source.tamper(script);
        source.resume();
        let verdict = source.verdict();
        assert_eq!(verdict["state"], "failed", "{verdict}");
        assert_eq!(
            verdict["reason"],
            reason,
            "{script}\n{}",
            source.db.c.logs()
        );
        assert!(verdict["completed_at"].is_string(), "{verdict}");
        source.check_test_said_and_did_nothing_else(before, written);
        source.db.c.stop();
    }

    // Another cluster's backup, one of another time, and a time the log does not reach.
    for (change, until, reason) in [
        ("r['cluster'] = '1'", None, "wrong_data"),
        ("r['mark'] = '2098-01-01T00:00:00Z'", None, "wrong_data"),
        ("", Some(later.as_str()), "target_unreachable"),
    ] {
        let kept = source.change_record(change);
        let before = source.test(&Wanted::of(DAILY, until), &[]);
        let verdict = source.verdict();
        assert_eq!(
            verdict["reason"],
            reason,
            "{change}\n{}",
            source.db.c.logs()
        );
        source.check_test_said_and_did_nothing_else(before, written);
        source.db.c.stop();
        source.change_record(&format!("r = json.loads({kept:?})"));
    }

    // An engine that runs and takes no write: the agent's database takes no file.
    // Not final at once: it is tried again until `give_up_at`.
    let mut wanted = Wanted::of(DAILY, None);
    wanted.give_up_at = soon(120);
    let before = source.test(
        &wanted,
        &[("ORIGIN_DB_AGENT_PAUSE_AT", "restore-test-write")],
    );
    source.db.c.wait_step("restore-test-write");
    // As something an attempt left behind: none is there when the next starts.
    assert!(
        docker(&[
            "exec",
            "-d",
            "-u",
            "postgres",
            &source.db.c.name,
            "sleep",
            "600"
        ])
        .ok
    );
    assert!(source.runs_process("sleep"));
    let psql = "$bin/psql -h /run/postgresql/restore -d postgres -Atc";
    source.tamper(&format!(
        "oid=$({psql} \"SET statement_timeout = 0; SELECT oid FROM pg_database WHERE datname = 'origin_agent'\" | tail -1)\n\
         chmod 500 \"$d/base/$oid\""
    ));
    source.resume();
    let verdict = source.verdict();
    assert_eq!(verdict["reason"], "write_failed", "{}", source.db.c.logs());
    assert!(!source.runs_process("sleep"));
    assert!(!source.runs_process("postgres"));
    source.check_test_said_and_did_nothing_else(before, written);
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_kill_at_any_step_of_a_restore_test_is_made_good_by_the_next_start() {
    let mut source = Source::make_with(known);
    let written = source.writes();
    let between = source.between.clone();

    for step in [
        "restore-check",
        "restore-fetch",
        "restore-fetched",
        "restore-recover",
        // The end of recovery, before the source's configuration is replaced.
        "restore-recovered",
        "restore-test-check",
        "restore-test-write",
        // With the table of the write check left behind.
        "restore-test-written",
    ] {
        let before = source.test(
            &Wanted::of(DAILY, Some(&between)),
            &[("ORIGIN_DB_AGENT_PAUSE_AT", step)],
        );
        source.db.c.wait_step(step);
        let started = source.wait_test(step, |t| t["started_at"].is_string())["started_at"].clone();
        source.db.c.kill();
        source.db.c.start();
        // It may come by the step again.
        source.resume();
        let verdict = source.verdict();
        assert_eq!(
            verdict["state"],
            "passed",
            "{step}: {verdict}\n{}",
            source.db.c.logs()
        );
        assert_eq!(verdict["started_at"], started, "{step}: {verdict}");
        source.check_test_said_and_did_nothing_else(before, written);
        source.db.c.stop();
    }

    // Killed once the verdict is written and before it is reported.
    let before = source.test(
        &Wanted::of(DAILY, Some(&between)),
        &[("ORIGIN_DB_AGENT_PAUSE_AT", "restore-test-verdict")],
    );
    source.db.c.wait_step("restore-test-verdict");
    let kept = docker(&[
        "exec",
        &source.db.c.name,
        "cat",
        "/var/lib/postgresql/restore-test-verdict.json",
    ]);
    let kept: Value = serde_json::from_str(&kept.stdout).unwrap();
    let checks = source
        .db
        .c
        .logs()
        .matches("step=restore-test-check")
        .count();
    source.db.c.kill();
    source.db.c.start();
    assert_eq!(source.verdict(), kept);
    assert_eq!(
        source
            .db
            .c
            .logs()
            .matches("step=restore-test-check")
            .count(),
        checks
    );
    assert!(!source.runs_process("postgres"));
    source.check_test_said_and_did_nothing_else(before, written);
}

#[test]
#[ignore = "needs Docker and ORIGIN_DB_TEST_IMAGE"]
fn a_restore_test_ends_for_another_id_or_when_withdrawn_and_its_volume_gets_no_database() {
    const OTHER: &str = "5f0c2a9e-7d31-4b86-a0f4-92c1d8e6b357";
    let mut source = Source::make();
    let written = source.writes();
    let wanted = Wanted::of(DAILY, None);
    let desired = |id: Option<&str>| {
        let test = id.map_or_else(String::new, |id| {
            format!(
                r#","restore_test":{{"id":"{id}","from":{{"endpoint":"{STORAGE}","region":"r1","bucket":"{BUCKET}"}},"backup":{{"id":"{}","kind":"{}"}},"give_up_at":"{NO_END}"}}"#,
                DAILY.0, DAILY.1
            )
        });
        format!(
            r#"{{"engine":"postgresql","engine_version":"{}","parameters":{{}}{test}}}"#,
            major()
        )
    };

    // Held up in its fetch, which the other id ends.
    source.db.stub.storage("hang");
    let before = source.test(&wanted, &[]);
    source.wait_test("a fetch", |t| t["state"] == "fetching");
    until("the backup is asked for", &source.db.c, || {
        source.db.c.logs().contains("step=restore-check")
    });
    source.db.stub.desire(&desired(Some(OTHER)));
    let found = source.wait_test("the other id", |t| {
        t["id"] == OTHER && t["state"] == "failed"
    });
    assert_eq!(found["reason"], "volume_in_use", "{found}");
    assert_eq!(found["started_at"], found["completed_at"], "{found}");
    assert!(!source.on_volume("restore-test-verdict.json"));
    until("the fetch has ended", &source.db.c, || {
        !source.runs_process("wal-g")
    });
    source.check_test_said_and_did_nothing_else(before, written);

    // The first test was not ended for good: with its id it goes on, and an
    // answer without one withdraws it.
    source.db.stub.desire(&desired(Some(TEST)));
    source.wait_test("the first id", |t| {
        t["id"] == TEST && t["state"] == "fetching"
    });
    let withdrawn = source.db.stub.reports().len();
    source.db.stub.desire(&desired(None));
    source
        .db
        .stub
        .wait_report(withdrawn, &[r#""state":"stopped""#]);
    until("the fetch has ended", &source.db.c, || {
        !source.runs_process("wal-g")
    });
    assert!(source.test_report().is_none());
    source.db.stub.storage("");

    // Whatever is desired later, also after a restart, there is no database.
    source.db.c.stop();
    let skip = source.db.stub.reports().len();
    source.db.c.start();
    source.db.stub.wait_report(skip, &[r#""state":"stopped""#]);
    std::thread::sleep(Duration::from_secs(3));
    assert!(!source.has_data());
    assert!(!source.runs_process("postgres"));
    assert!(!source.db.c.logs().contains("step=initdb"));
    assert!(source.on_volume("restore-test.json"));
    assert!(!source.on_volume("restore-test-verdict.json"));
    source.db.c.stop();

    // Withdrawn while an engine holds the restored data.
    let before = source.test(
        &wanted,
        &[("ORIGIN_DB_AGENT_PAUSE_AT", "restore-recovered")],
    );
    source.db.c.wait_step("restore-recovered");
    assert!(source.runs_process("postgres"));
    let withdrawn = source.db.stub.reports().len();
    source.db.stub.desire(&desired(None));
    source
        .db
        .stub
        .wait_report(withdrawn, &[r#""state":"stopped""#]);
    source.resume();
    until("the engine has stopped", &source.db.c, || {
        !source.runs_process("postgres")
    });
    assert!(source.test_report().is_none());
    assert!(!source.on_volume("restore-test-verdict.json"));
    assert_eq!(source.db.stub.signing_requests().len(), before.1);
    assert_holds_nothing_of_the_engines(&source.db.c.logs());
    source.db.c.stop();

    // A service that goes away does not end a test.
    source.test(
        &wanted,
        &[("ORIGIN_DB_AGENT_PAUSE_AT", "restore-recovered")],
    );
    source.db.c.wait_step("restore-recovered");
    source.db.stub.stop();
    source.resume();
    until("the test has passed", &source.db.c, || {
        source.db.c.logs().contains("has passed")
    });
    assert!(source.on_volume("restore-test-verdict.json"));
}
