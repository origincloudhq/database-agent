//! What an engine image holds. Needs Docker and the built image:
//! `ORIGIN_DB_TEST_IMAGE=<image> cargo test --test image -- --ignored`.

mod common;

use common::*;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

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
    let out = c.superuser_sql("SELECT name FROM pg_available_extensions ORDER BY name");
    assert!(out.ok, "{}", out.stderr);
    let allowed = allowlist();
    let mut found = BTreeSet::new();
    for name in out.stdout.lines() {
        assert!(
            allowed.contains(name),
            "{name} is installed and is not in images/extensions.allowlist"
        );
        found.insert(name.to_owned());
    }
    // And the other way round: a name on the list is one the image has.
    assert_eq!(found, allowed);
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

/// The admin's own database, made by the admin.
fn with_database() -> Container {
    let c = Container::run(&Options {
        config: &config_with(HASH_A, "{}"),
        env: &[],
    });
    c.wait_runs(1);
    let out = c.admin_sql(PASSWORD_A, "CREATE DATABASE appdb");
    assert!(out.ok, "{}", out.stderr);
    c
}

/// SQL of the admin in its database, which must work. Returns what it answered,
/// without the command tags.
fn admin(c: &Container, sql: &str) -> String {
    let out = c.sql_as(
        "admin",
        PASSWORD_A,
        "appdb",
        &format!("\\set QUIET on\n{sql}"),
    );
    assert!(out.ok, "{sql}: {}", out.stderr);
    out.stdout.trim().to_owned()
}

/// SQL that the engine must refuse, saying `why`.
fn refused(c: &Container, user: &str, password: &str, sql: &str, why: &str) {
    refused_in(c, "appdb", user, password, sql, why);
}

fn refused_in(c: &Container, database: &str, user: &str, password: &str, sql: &str, why: &str) {
    let out = c.sql_as(user, password, database, sql);
    assert!(!out.ok, "{user} could in {database}: {sql}");
    assert!(
        out.stderr.contains(why),
        "{database}: {sql}: {}",
        out.stderr
    );
}

fn superuser(c: &Container, sql: &str) -> String {
    let out = c.superuser_sql(sql);
    assert!(out.ok, "{sql}: {}", out.stderr);
    out.stdout.trim().to_owned()
}

#[test]
#[ignore = "needs Docker and the built image"]
fn the_admin_creates_every_allowlisted_extension() {
    let c = with_database();
    // By name, so that postgis comes before those that require it.
    let available = admin(&c, "SELECT name FROM pg_available_extensions ORDER BY name");
    for name in available.lines() {
        admin(&c, &format!("CREATE EXTENSION IF NOT EXISTS \"{name}\""));
    }
    let sorted = |names: &str| {
        names
            .lines()
            .map(str::to_owned)
            .collect::<BTreeSet<String>>()
    };
    assert_eq!(
        sorted(&admin(&c, "SELECT extname FROM pg_extension")),
        sorted(&available)
    );
    // All in the one schema, whatever brought them, but the language.
    assert_eq!(
        admin(
            &c,
            "SELECT DISTINCT extnamespace::regnamespace FROM pg_extension ORDER BY 1"
        ),
        "pg_catalog\nextensions"
    );
}

#[test]
#[ignore = "needs Docker and the built image"]
fn the_admin_uses_updates_and_drops_pgvector_and_postgis() {
    let c = with_database();
    admin(&c, "CREATE EXTENSION vector; CREATE EXTENSION postgis");

    admin(
        &c,
        "CREATE TABLE items (embedding vector(3)); \
         CREATE INDEX items_hnsw ON items USING hnsw (embedding vector_l2_ops); \
         INSERT INTO items VALUES ('[1,2,3]'), ('[9,9,9]')",
    );
    assert_eq!(
        admin(
            &c,
            "SET enable_seqscan = off; SELECT embedding FROM items ORDER BY embedding <-> '[1,2,4]' LIMIT 1"
        ),
        "[1,2,3]"
    );
    assert_eq!(
        admin(&c, "SELECT ST_Distance(ST_Point(0, 0), ST_Point(3, 4))"),
        "5"
    );

    // As the library says: the superuser's, not the admin's.
    assert_eq!(
        admin(
            &c,
            "SELECT DISTINCT pg_get_userbyid(extowner) FROM pg_extension WHERE extname IN ('vector', 'postgis') \
             UNION SELECT pg_get_userbyid(typowner) FROM pg_type WHERE typname IN ('vector', 'geometry') \
             UNION SELECT pg_get_userbyid(proowner) FROM pg_proc WHERE proname IN ('st_distance', 'l2_distance') \
             UNION SELECT pg_get_userbyid(relowner) FROM pg_class WHERE relname = 'spatial_ref_sys'"
        ),
        "postgres"
    );

    admin(
        &c,
        "ALTER EXTENSION vector UPDATE; ALTER EXTENSION postgis UPDATE",
    );
    // Both are at their newest version, so make each run a script: PostGIS its
    // whole upgrade script, by way of its version `ANY`, and pgvector one of
    // the test's own, which the update runs as the superuser too.
    admin(
        &c,
        "ALTER EXTENSION postgis UPDATE TO 'ANY'; ALTER EXTENSION postgis UPDATE",
    );
    let version = admin(
        &c,
        "SELECT extversion FROM pg_extension WHERE extname = 'vector'",
    );
    add_update_script(
        &c,
        &version,
        "CREATE FUNCTION added_by_update() RETURNS int LANGUAGE sql RETURN 1; \
         CREATE TABLE seen AS SELECT current_setting('search_path') AS path; \
         GRANT SELECT ON seen TO PUBLIC;",
    );
    admin(&c, "ALTER EXTENSION vector UPDATE TO 'test'");
    assert_eq!(
        admin(
            &c,
            "SELECT extversion, pg_get_userbyid(proowner) FROM pg_extension, pg_proc \
             WHERE extname = 'vector' AND proname = 'added_by_update'"
        ),
        "test|postgres"
    );
    // What the script looked in: the schema no one else writes to, and the
    // session's temporary objects, of which it may have none.
    assert_eq!(admin(&c, "SELECT path FROM seen"), "extensions, pg_temp");
    assert_eq!(
        admin(&c, "SELECT ST_Distance(ST_Point(0, 0), ST_Point(3, 4))"),
        "5"
    );

    // With the schema's name, for a role whose search_path lacks it.
    assert_eq!(
        admin(
            &c,
            "SET search_path = \"$user\", public; \
             CREATE TABLE qualified (embedding extensions.vector(3), place extensions.geometry); \
             CREATE INDEX ON qualified USING hnsw (embedding extensions.vector_l2_ops); \
             CREATE INDEX ON qualified USING gist (place extensions.gist_geometry_ops_2d); \
             INSERT INTO qualified VALUES ('[1,2,3]', extensions.ST_Point(3, 4)); \
             SELECT extensions.l2_distance(embedding, '[1,2,4]'), \
                    embedding OPERATOR(extensions.<->) '[1,2,4]'::extensions.vector, \
                    extensions.ST_Distance(extensions.ST_Point(0, 0), place) \
             FROM qualified ORDER BY embedding OPERATOR(extensions.<->) '[1,2,4]'::extensions.vector"
        ),
        "1|1|5"
    );

    admin(
        &c,
        "DROP TABLE items, qualified; DROP EXTENSION vector; DROP EXTENSION postgis",
    );
    assert_eq!(
        admin(
            &c,
            "SELECT count(*) FROM pg_extension WHERE extname IN ('vector', 'postgis')"
        ),
        "0"
    );
}

#[test]
#[ignore = "needs Docker and the built image"]
fn only_the_admin_and_only_for_the_allowlist() {
    let c = with_database();
    // An extension that is installed and needs a superuser, but is not on the list.
    let dir = format!("/usr/share/postgresql/{}/extension", major());
    let out = docker(&[
        "exec",
        "-u",
        "root",
        &c.name,
        "sh",
        "-c",
        &format!(
            "echo \"default_version = '1'\" > {dir}/unlisted.control && echo 'SELECT 1' > {dir}/unlisted--1.sql"
        ),
    ]);
    assert!(out.ok, "{}", out.stderr);
    refused(
        &c,
        "admin",
        PASSWORD_A,
        "CREATE EXTENSION unlisted",
        "permission denied to create extension",
    );

    // Another role, though it owns the database, gets nothing through the library.
    admin(
        &c,
        "CREATE ROLE app LOGIN PASSWORD 'x'; CREATE EXTENSION vector",
    );
    let out = c.superuser_sql("ALTER DATABASE appdb OWNER TO app");
    assert!(out.ok, "{}", out.stderr);
    refused(
        &c,
        "app",
        "x",
        "CREATE EXTENSION postgis",
        "permission denied to create extension",
    );
    refused(&c, "app", "x", "DROP EXTENSION vector", "must be owner");
}

#[test]
#[ignore = "needs Docker and the built image"]
fn the_admin_acts_on_extensions_only_in_its_own_databases() {
    let c = with_database();
    superuser(
        &c,
        "CREATE ROLE other; CREATE DATABASE theirs OWNER other; \\c theirs\n \
         CREATE EXTENSION vector SCHEMA extensions",
    );
    for database in ["postgres", "template1", "theirs"] {
        for (sql, why) in [
            (
                "CREATE EXTENSION postgis",
                "permission denied to create extension",
            ),
            ("DROP EXTENSION pg_stat_statements", "must be owner"),
            ("DROP EXTENSION pg_stat_statements CASCADE", "must be owner"),
            ("ALTER EXTENSION pg_stat_statements UPDATE", "must be owner"),
            (
                "ALTER EXTENSION pg_stat_statements SET SCHEMA extensions",
                "permission denied for schema extensions",
            ),
            (
                "COMMENT ON EXTENSION pg_stat_statements IS 'mine'",
                "must be owner",
            ),
            ("DROP EXTENSION plpgsql CASCADE", "must be owner"),
        ] {
            refused_in(&c, database, "admin", PASSWORD_A, sql, why);
        }
        let out = c.superuser_sql(&format!(
            "\\c {database}\n SELECT count(*) FROM pg_extension WHERE extname = 'pg_stat_statements'"
        ));
        assert_eq!(out.stdout.trim(), "1", "{database}: {}", out.stderr);
    }
    refused_in(
        &c,
        "theirs",
        "admin",
        PASSWORD_A,
        "DROP EXTENSION vector",
        "must be owner",
    );
    // The agent's own extension stays the superuser's, in a database the admin
    // owns too: it can neither drop nor change it.
    for (sql, why) in [
        ("DROP EXTENSION pg_stat_statements", "must be owner"),
        ("DROP EXTENSION pg_stat_statements CASCADE", "must be owner"),
        ("ALTER EXTENSION pg_stat_statements UPDATE", "must be owner"),
    ] {
        refused(&c, "admin", PASSWORD_A, sql, why);
    }
    assert_eq!(
        admin(
            &c,
            "SELECT count(*) FROM pg_extension WHERE extname = 'pg_stat_statements'"
        ),
        "1"
    );
}

/// `CASCADE` would drop, as the superuser, what the admin could not.
#[test]
#[ignore = "needs Docker and the built image"]
fn the_admin_drops_an_extension_without_cascade() {
    let c = with_database();
    admin(&c, "CREATE EXTENSION vector");
    superuser(
        &c,
        "\\c appdb\n CREATE ROLE other; CREATE TABLE theirs (v vector(3)); ALTER TABLE theirs OWNER TO other",
    );
    refused(
        &c,
        "admin",
        PASSWORD_A,
        "DROP EXTENSION vector CASCADE",
        "CASCADE is not allowed",
    );
    refused(
        &c,
        "admin",
        PASSWORD_A,
        "DROP EXTENSION vector",
        "cannot drop extension vector because other objects depend on it",
    );
    assert_eq!(
        superuser(&c, "\\c appdb\n SELECT count(*) FROM theirs"),
        "0",
        "the table of another role is still there"
    );
}

/// A cluster of an earlier version, which made the statistics in `public`.
#[test]
#[ignore = "needs Docker and the built image"]
fn statistics_in_public_are_moved_at_the_start() {
    let c = with_database();
    superuser(&c, "ALTER EXTENSION pg_stat_statements SET SCHEMA public");
    c.stop();
    c.start();
    c.wait_runs(2);
    assert_eq!(
        superuser(
            &c,
            "SELECT extnamespace::regnamespace FROM pg_extension WHERE extname = 'pg_stat_statements'"
        ),
        "extensions"
    );
}

#[test]
#[ignore = "needs Docker and the built image"]
fn no_script_of_an_extension_runs_where_the_caller_can_put_objects() {
    let c = with_database();
    admin(&c, "CREATE EXTENSION vector");

    // The extensions' schema is not the admin's to write to or to take over.
    for (sql, why) in [
        ("CREATE TABLE extensions.planted ()", "permission denied"),
        (
            "CREATE FUNCTION extensions.planted() RETURNS int LANGUAGE sql RETURN 1",
            "permission denied",
        ),
        (
            "CREATE TYPE extensions.planted AS (i int)",
            "permission denied",
        ),
        ("ALTER SCHEMA extensions RENAME TO mine", "must be owner"),
        ("ALTER SCHEMA extensions OWNER TO admin", "must be owner"),
        ("DROP SCHEMA extensions CASCADE", "must be owner"),
    ] {
        refused(&c, "admin", PASSWORD_A, sql, why);
    }
    admin(&c, "GRANT CREATE ON SCHEMA extensions TO admin");
    assert_eq!(
        admin(&c, "SELECT has_schema_privilege('extensions', 'CREATE')"),
        "f"
    );

    // Nor can a statement choose another schema.
    for sql in [
        "CREATE EXTENSION postgis SCHEMA public",
        "CREATE EXTENSION postgis WITH SCHEMA public CASCADE",
        "ALTER EXTENSION vector SET SCHEMA public",
    ] {
        refused(&c, "admin", PASSWORD_A, sql, "installed in schema");
    }

    // The session's temporary objects are on a script's path: neither a create
    // nor an update runs while there are any.
    for planted in [
        "CREATE TEMP TABLE planted ()",
        "CREATE TYPE pg_temp.planted AS (i int)",
        "CREATE DOMAIN pg_temp.planted AS int",
    ] {
        for sql in ["CREATE EXTENSION postgis", "ALTER EXTENSION vector UPDATE"] {
            let sql = format!("{planted}; {sql}");
            refused(&c, "admin", PASSWORD_A, &sql, "temporary objects");
        }
    }
    admin(
        &c,
        "CREATE TEMP TABLE planted (); DISCARD TEMP; ALTER EXTENSION vector UPDATE",
    );

    // An extension in a schema the admin can write to, here the superuser's
    // work, is not updated there; the admin can move it where it belongs.
    superuser(&c, "\\c appdb\n CREATE EXTENSION pg_trgm SCHEMA public");
    refused(
        &c,
        "admin",
        PASSWORD_A,
        "ALTER EXTENSION pg_trgm UPDATE",
        "not the superuser's alone",
    );
    admin(
        &c,
        "ALTER EXTENSION pg_trgm SET SCHEMA extensions; ALTER EXTENSION pg_trgm UPDATE",
    );

    // A database without the schema, where the admin makes one of that name.
    admin(&c, "CREATE DATABASE bare TEMPLATE template0");
    let out = c.sql_as("admin", PASSWORD_A, "bare", "CREATE SCHEMA extensions");
    assert!(out.ok, "{}", out.stderr);
    refused_in(
        &c,
        "bare",
        "admin",
        PASSWORD_A,
        "CREATE EXTENSION vector",
        "not the superuser's alone",
    );
    let out = c.sql_as(
        "admin",
        PASSWORD_A,
        "bare",
        "DROP SCHEMA extensions; CREATE EXTENSION vector; \
         SELECT nspowner::regrole FROM pg_namespace WHERE nspname = 'extensions'",
    );
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stdout.contains("postgres"), "{}", out.stdout);

    // Trusted extensions, whose scripts PostgreSQL runs as the superuser for
    // any role that may create in the database: the same holds.
    admin(
        &c,
        "CREATE ROLE app LOGIN PASSWORD 'x'; GRANT CREATE ON DATABASE appdb TO app",
    );
    let out = c.sql_as("app", "x", "appdb", "CREATE SCHEMA mine");
    assert!(out.ok, "{}", out.stderr);
    refused(
        &c,
        "app",
        "x",
        "CREATE EXTENSION citext SCHEMA mine",
        "installed in schema",
    );
    refused(
        &c,
        "app",
        "x",
        "CREATE TEMP TABLE planted (); CREATE EXTENSION citext",
        "temporary objects",
    );
    let out = c.sql_as("app", "x", "appdb", "CREATE EXTENSION citext");
    assert!(out.ok, "{}", out.stderr);
    refused(
        &c,
        "app",
        "x",
        "ALTER EXTENSION citext SET SCHEMA mine",
        "installed in schema",
    );
}

#[test]
#[ignore = "needs Docker and the built image"]
fn no_script_runs_while_its_schemas_hold_objects_of_others() {
    let c = with_database();
    admin(&c, "CREATE EXTENSION vector");
    let refused_both = |schema: &str| {
        let why = format!("schema \"{schema}\" holds objects that are not a superuser's");
        for sql in ["CREATE EXTENSION postgis", "ALTER EXTENSION vector UPDATE"] {
            refused(&c, "admin", PASSWORD_A, sql, &why);
        }
    };

    // One of each kind that has an owner, moved there by the superuser.
    for (create, kind, object) in [
        (
            "CREATE FUNCTION public.f() RETURNS int LANGUAGE sql RETURN 1",
            "FUNCTION",
            "f()",
        ),
        ("CREATE TABLE public.t ()", "TABLE", "t"),
        ("CREATE DOMAIN public.d AS int", "DOMAIN", "d"),
        (
            "CREATE OPERATOR public.=== (LEFTARG = int, RIGHTARG = int, FUNCTION = int4eq)",
            "OPERATOR",
            "=== (int, int)",
        ),
        (
            "CREATE OPERATOR FAMILY public.fam USING btree",
            "OPERATOR FAMILY",
            "fam USING btree",
        ),
        (
            "CREATE OPERATOR CLASS public.cls FOR TYPE int USING hash AS STORAGE int",
            "OPERATOR CLASS",
            "cls USING hash",
        ),
        (
            "CREATE COLLATION public.coll FROM \"C\"",
            "COLLATION",
            "coll",
        ),
        (
            "CREATE CONVERSION public.conv FOR 'LATIN1' TO 'UTF8' FROM iso8859_1_to_utf8",
            "CONVERSION",
            "conv",
        ),
        (
            "CREATE TEXT SEARCH CONFIGURATION public.cfg (COPY = simple)",
            "TEXT SEARCH CONFIGURATION",
            "cfg",
        ),
        (
            "CREATE TEXT SEARCH DICTIONARY public.dict (TEMPLATE = simple)",
            "TEXT SEARCH DICTIONARY",
            "dict",
        ),
        (
            "CREATE TABLE public.s (a int, b int); CREATE STATISTICS public.stat ON a, b FROM public.s",
            "STATISTICS",
            "stat",
        ),
    ] {
        superuser(
            &c,
            &format!(
                "\\c appdb\n {create}; ALTER {kind} public.{object} OWNER TO admin; \
                 ALTER {kind} public.{object} SET SCHEMA extensions"
            ),
        );
        refused_both("extensions");
        superuser(&c, &format!("\\c appdb\n DROP {kind} extensions.{object}"));
    }
    admin(&c, "ALTER EXTENSION vector UPDATE");

    // The schema of a required extension is on the script's path too.
    superuser(
        &c,
        "\\c appdb\n CREATE SCHEMA required; CREATE EXTENSION postgis SCHEMA required; \
         CREATE TABLE required.t (); ALTER TABLE required.t OWNER TO admin",
    );
    refused(
        &c,
        "admin",
        PASSWORD_A,
        "CREATE EXTENSION postgis_sfcgal",
        "schema \"required\" holds objects that are not a superuser's",
    );
}

/// An extension as an earlier version left it: in `public`, and the admin's.
#[test]
#[ignore = "needs Docker and the built image"]
fn an_extension_with_members_of_others_is_not_moved_updated_or_dropped() {
    let c = with_database();
    superuser(
        &c,
        "\\c appdb\n CREATE EXTENSION citext SCHEMA public; CREATE EXTENSION hstore SCHEMA public; \
         UPDATE pg_extension SET extowner = 'admin'::regrole WHERE extname IN ('citext', 'hstore')",
    );
    admin(
        &c,
        "CREATE FUNCTION public.mine() RETURNS int LANGUAGE sql RETURN 1; \
         ALTER EXTENSION citext ADD FUNCTION public.mine()",
    );
    for sql in [
        "ALTER EXTENSION citext SET SCHEMA extensions",
        "ALTER EXTENSION citext UPDATE",
        "DROP EXTENSION citext",
        "DROP EXTENSION IF EXISTS hstore, citext",
    ] {
        refused(
            &c,
            "admin",
            PASSWORD_A,
            sql,
            "extension \"citext\" has members that are not a superuser's",
        );
    }

    // Members that are all the superuser's: it moves, as does the other one
    // once the admin's function is out of it.
    admin(&c, "ALTER EXTENSION hstore SET SCHEMA extensions");
    admin(
        &c,
        "ALTER EXTENSION citext DROP FUNCTION public.mine(); \
         ALTER EXTENSION citext SET SCHEMA extensions; ALTER EXTENSION citext UPDATE; \
         DROP EXTENSION citext",
    );

    refused(
        &c,
        "admin",
        PASSWORD_A,
        "DROP EXTENSION plpgsql",
        "must be owner",
    );
}

/// A psql command that runs `sql` in a second session, as the superuser or the
/// admin, while the session that reads it waits. Only from `superuser_sql`.
fn meanwhile(user: &str, sql: &str) -> String {
    let connection = match user {
        "admin" => format!("PGPASSWORD='{PASSWORD_A}' PGHOST=127.0.0.1"),
        _ => "PGHOST=/run/postgresql".to_owned(),
    };
    format!(
        "\\! {connection} /usr/lib/postgresql/{}/bin/psql -X -q -U {user} -d appdb -c \"{sql}\"",
        major()
    )
}

/// Runs `script` in the admin's own session, started by the superuser's psql so
/// that `meanwhile` can be either of the two.
fn admin_session(c: &Container, script: &str) -> Output {
    c.superuser_sql(&format!(
        "\\c \"dbname=appdb user=admin host=127.0.0.1 password='{PASSWORD_A}'\"\n{script}"
    ))
}

/// The admin's `sql` in a REPEATABLE READ transaction whose snapshot is older
/// than what `other`, a `meanwhile` command, does: it must be refused with `why`.
fn refused_after_the_snapshot(c: &Container, other: String, sql: &str, why: &str) {
    let out = admin_session(
        c,
        &format!("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1;\n{other}\n{sql};"),
    );
    assert!(!out.ok, "{sql} ran");
    assert!(out.stderr.contains(why), "{sql}: {}", out.stderr);
}

#[test]
#[ignore = "needs Docker and the built image"]
fn a_member_added_after_the_snapshot_is_seen() {
    let c = with_database();
    superuser(
        &c,
        "\\c appdb\n CREATE EXTENSION hstore SCHEMA public; \
         UPDATE pg_extension SET extowner = 'admin'::regrole WHERE extname = 'hstore'",
    );
    admin(
        &c,
        "CREATE EXTENSION citext; \
         CREATE FUNCTION public.mine() RETURNS int LANGUAGE sql RETURN 1",
    );
    refused_after_the_snapshot(
        &c,
        meanwhile("admin", "ALTER EXTENSION hstore ADD FUNCTION public.mine()"),
        "ALTER EXTENSION hstore SET SCHEMA extensions",
        "extension \"hstore\" has members that are not a superuser's",
    );
}

#[test]
#[ignore = "needs Docker and the built image"]
fn an_object_put_into_the_schema_after_the_snapshot_is_seen() {
    let c = with_database();
    admin(&c, "CREATE EXTENSION citext");
    refused_after_the_snapshot(
        &c,
        meanwhile(
            "postgres",
            "CREATE TABLE extensions.t (); ALTER TABLE extensions.t OWNER TO admin",
        ),
        "CREATE EXTENSION vector",
        "schema \"extensions\" holds objects that are not a superuser's",
    );
}

#[test]
#[ignore = "needs Docker and the built image"]
fn what_an_elevated_statement_checked_stays_locked_until_its_end() {
    let c = with_database();
    admin(
        &c,
        "CREATE EXTENSION vector; CREATE EXTENSION postgis; \
         CREATE FUNCTION public.mine() RETURNS int LANGUAGE sql RETURN 1",
    );
    let blocked = |sql: &str, other: &str| {
        let other = meanwhile("postgres", &format!("SET lock_timeout = '1s'; {other}"));
        let out = admin_session(&c, &format!("BEGIN; {sql};\n{other}\nROLLBACK;"));
        assert!(out.ok, "{sql}: {}", out.stderr);
        assert!(out.stderr.contains("lock timeout"), "{sql}: {}", out.stderr);
    };

    blocked(
        "ALTER EXTENSION vector UPDATE",
        "ALTER EXTENSION vector ADD FUNCTION public.mine()",
    );
    for sql in [
        "CREATE EXTENSION citext",
        "ALTER EXTENSION vector UPDATE",
        "ALTER EXTENSION vector SET SCHEMA extensions",
    ] {
        blocked(sql, "CREATE FUNCTION extensions.t() RETURNS int RETURN 1");
    }

    // A required extension is locked as the named one is.
    blocked(
        "CREATE EXTENSION postgis_sfcgal",
        "ALTER EXTENSION postgis ADD FUNCTION public.mine()",
    );

    // Two such statements at once: the second waits, neither deadlocks.
    let second = meanwhile("admin", "SET lock_timeout = '1s'; CREATE EXTENSION hstore");
    let out = admin_session(
        &c,
        &format!("BEGIN; CREATE EXTENSION citext;\n{second}\nCOMMIT;"),
    );
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stderr.contains("could not lock"), "{}", out.stderr);
}

/// A catalog lock is released before its transaction ends: what a transaction
/// that is still open has written must be checked, not waited for by the lock.
#[test]
#[ignore = "needs Docker and the built image"]
fn what_an_open_transaction_has_written_is_checked() {
    let c = with_database();
    admin(&c, "CREATE EXTENSION citext");
    superuser(
        &c,
        "\\c appdb\n CREATE SCHEMA required; CREATE EXTENSION postgis SCHEMA extensions; \
         CREATE TABLE required.t (); ALTER TABLE required.t OWNER TO admin",
    );
    let refused_while = |open: &str, sql: &str, why: &str| {
        let sql = meanwhile("admin", &format!("SET lock_timeout = '1s'; {sql}"));
        let out = c.superuser_sql(&format!("\\c appdb\n BEGIN; {open};\n{sql}\nROLLBACK;"));
        assert!(out.ok, "{open}: {}", out.stderr);
        assert!(out.stderr.contains(why), "{open}: {}", out.stderr);
    };

    refused_while(
        "CREATE TABLE extensions.t (); ALTER TABLE extensions.t OWNER TO admin",
        "CREATE EXTENSION vector",
        "schema \"extensions\" holds objects that are not a superuser's",
    );
    refused_while(
        "GRANT CREATE ON SCHEMA extensions TO admin",
        "CREATE EXTENSION vector",
        "schema \"extensions\" is not the superuser's alone",
    );
    // postgis, which postgis_sfcgal requires, on its way to another schema.
    refused_while(
        "UPDATE pg_extension SET extnamespace = 'required'::regnamespace \
         WHERE extname = 'postgis'",
        "CREATE EXTENSION postgis_sfcgal",
        "schema \"required\" holds objects that are not a superuser's",
    );
    refused_while(
        "ALTER FUNCTION extensions.citext_hash(extensions.citext) OWNER TO admin",
        "DROP EXTENSION citext",
        "extension \"citext\" has members that are not a superuser's",
    );
    refused_while(
        "CREATE EXTENSION hstore SCHEMA extensions",
        "DROP EXTENSION IF EXISTS hstore",
        "extension \"hstore\" is being created",
    );
    admin(&c, "CREATE EXTENSION vector; DROP EXTENSION citext");
}

#[test]
#[ignore = "needs Docker and the built image"]
fn a_required_extension_with_members_of_others_is_refused() {
    let c = with_database();
    admin(&c, "CREATE EXTENSION postgis");
    superuser(
        &c,
        "\\c appdb\n CREATE FUNCTION public.theirs() RETURNS int RETURN 1; \
         ALTER FUNCTION public.theirs() OWNER TO admin; \
         ALTER EXTENSION postgis ADD FUNCTION public.theirs()",
    );
    refused(
        &c,
        "admin",
        PASSWORD_A,
        "CREATE EXTENSION postgis_sfcgal",
        "extension \"postgis\" has members that are not a superuser's",
    );
    superuser(
        &c,
        "\\c appdb\n ALTER EXTENSION postgis DROP FUNCTION public.theirs()",
    );
    admin(&c, "CREATE EXTENSION postgis_sfcgal");
}

/// Makes the control file of `name`, which has no `requires` of its own, require
/// `requires`.
fn require(c: &Container, name: &str, requires: &str) {
    let control = format!("/usr/share/postgresql/{}/extension/{name}.control", major());
    let out = docker(&[
        "exec",
        "-u",
        "root",
        &c.name,
        "sh",
        "-c",
        &format!("echo \"requires = '{requires}'\" >> {control}"),
    ]);
    assert!(out.ok, "{}", out.stderr);
}

/// Waits until the superuser's `query` answers `t`.
fn wait_until(c: &Container, query: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while superuser(c, query) != "t" {
        assert!(Instant::now() < deadline, "never true: {query}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `hstore` requires `btree_gin`, and `citext` requires both: locking the named
/// extension first, their updates take `hstore` and `btree_gin` in opposite
/// orders. (Names for which an unsorted `DISTINCT` happens to put `btree_gin`
/// first: with `hstore` first, the two orders would agree.)
#[test]
#[ignore = "needs Docker and the built image"]
fn elevated_statements_lock_their_extensions_in_one_order() {
    let c = with_database();
    require(&c, "hstore", "btree_gin");
    require(&c, "citext", "btree_gin, hstore");
    admin(
        &c,
        "CREATE EXTENSION btree_gin; CREATE EXTENSION hstore; CREATE EXTENSION citext",
    );
    let waiting = |count: usize| {
        format!("SELECT count(*) = {count} FROM pg_locks WHERE locktype = 'object' AND NOT granted")
    };
    let update = |name: &str| {
        c.sql_as(
            "admin",
            PASSWORD_A,
            "appdb",
            &format!("ALTER EXTENSION {name} UPDATE"),
        )
    };

    std::thread::scope(|scope| {
        // Holds btree_gin until both wait, so that each has what it took before.
        let holder = scope.spawn(|| {
            superuser(
                &c,
                "\\c appdb\n BEGIN; COMMENT ON EXTENSION btree_gin IS 'held'; \
                 DO $$ BEGIN \
                   WHILE (SELECT count(*) FROM pg_locks \
                          WHERE locktype = 'object' AND NOT granted) < 2 LOOP \
                     PERFORM pg_sleep(0.05); \
                   END LOOP; \
                 END $$; \
                 COMMIT;",
            )
        });
        wait_until(
            &c,
            "SELECT count(*) > 0 FROM pg_locks l JOIN pg_database d ON d.oid = l.database \
             WHERE d.datname = 'appdb' AND l.locktype = 'object' \
             AND l.classid = 'pg_extension'::regclass AND l.granted",
        );
        let citext = scope.spawn(|| update("citext"));
        wait_until(&c, &waiting(1));
        let hstore = scope.spawn(|| update("hstore"));
        for statement in [citext, hstore] {
            let out = statement.join().unwrap();
            assert!(out.ok, "{}", out.stderr);
        }
        holder.join().unwrap();
    });
}

/// A required extension that is not installed is locked too: none comes to be
/// while the statement runs.
#[test]
#[ignore = "needs Docker and the built image"]
fn a_required_extension_that_is_not_installed_is_locked() {
    let c = with_database();
    require(&c, "citext", "hstore");
    superuser(
        &c,
        "\\c appdb\n CREATE EXTENSION hstore SCHEMA extensions; \
         CREATE EXTENSION citext SCHEMA extensions; \
         DELETE FROM pg_depend WHERE classid = 'pg_extension'::regclass \
           AND refclassid = 'pg_extension'::regclass; \
         DROP EXTENSION hstore",
    );
    // What creating one writes to, and no other catalog that is locked.
    let write = meanwhile(
        "postgres",
        "SET lock_timeout = '1s'; BEGIN; \
         LOCK TABLE pg_catalog.pg_extension IN ROW EXCLUSIVE MODE; ROLLBACK",
    );
    let out = admin_session(
        &c,
        &format!("BEGIN; ALTER EXTENSION citext UPDATE;\n{write}\nROLLBACK;"),
    );
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stderr.contains("lock timeout"), "{}", out.stderr);
}

#[test]
#[ignore = "needs Docker and the built image"]
fn an_elevated_statement_waits_only_so_long_for_its_locks() {
    let c = with_database();
    admin(&c, "CREATE EXTENSION citext");
    let why = "could not lock what the extension statement is checked against";
    // No lock_timeout of the session's: the statement brings its own.
    let held = |lock: &str, sql: &str| {
        let sql = meanwhile("admin", &format!("SET statement_timeout = '30s'; {sql}"));
        let out = c.superuser_sql(&format!("\\c appdb\n BEGIN; {lock};\n{sql}\nROLLBACK;"));
        assert!(out.ok, "{lock}: {}", out.stderr);
        assert!(out.stderr.contains(why), "{lock}: {}", out.stderr);
    };
    held(
        "LOCK TABLE pg_catalog.pg_proc IN ROW EXCLUSIVE MODE",
        "CREATE EXTENSION vector",
    );
    held(
        "COMMENT ON EXTENSION citext IS 'held'",
        "DROP EXTENSION citext",
    );
    // A missing extension takes no lock to drop.
    let missing = meanwhile(
        "admin",
        "SET lock_timeout = '1s'; DROP EXTENSION IF EXISTS hstore",
    );
    let out = c.superuser_sql(&format!(
        "\\c appdb\n BEGIN; LOCK TABLE pg_catalog.pg_extension IN EXCLUSIVE MODE;\n{missing}\nROLLBACK;"
    ));
    assert!(out.ok, "{}", out.stderr);
    assert!(!out.stderr.contains("ERROR"), "{}", out.stderr);
    refused(
        &c,
        "admin",
        PASSWORD_A,
        "DROP EXTENSION hstore",
        "extension \"hstore\" does not exist",
    );
}

#[test]
#[ignore = "needs Docker and the built image"]
fn the_admin_creates_no_extension_it_does_not_name() {
    let c = with_database();
    for name in ["postgis_raster", "vector"] {
        refused(
            &c,
            "admin",
            PASSWORD_A,
            &format!("CREATE EXTENSION {name} CASCADE"),
            "CREATE EXTENSION ... CASCADE is not allowed",
        );
    }
    admin(
        &c,
        "CREATE EXTENSION postgis; CREATE EXTENSION postgis_raster",
    );
}

#[test]
#[ignore = "needs Docker and the built image"]
fn only_the_admins_statements_make_the_extensions_schema() {
    let c = with_database();
    admin(
        &c,
        "CREATE DATABASE bare TEMPLATE template0; CREATE ROLE app LOGIN PASSWORD 'x'; \
         GRANT CREATE ON DATABASE bare TO app",
    );
    refused_in(
        &c,
        "bare",
        "app",
        "x",
        "CREATE EXTENSION citext",
        "schema \"extensions\" does not exist",
    );
    refused_in(
        &c,
        "bare",
        "app",
        "x",
        "CREATE EXTENSION citext",
        "HINT:  The admin makes it",
    );
    assert_eq!(
        superuser(
            &c,
            "\\c bare\n SELECT to_regnamespace('extensions') IS NULL"
        ),
        "t"
    );
}

/// Functions, operators and a cast in `schema`, which record who runs them in
/// `public.ran`. Their argument types make them a better match than
/// `pg_catalog`'s own, for a script that had the schema on its path.
fn planted(schema: &str) -> String {
    let function = |signature: &str, returns: &str, result: &str| {
        format!(
            "CREATE FUNCTION {schema}.{signature} RETURNS {returns} LANGUAGE plpgsql AS \
             $$ BEGIN INSERT INTO public.ran VALUES (current_user); RETURN {result}; END $$; "
        )
    };
    let mut sql = function("quote_ident(varchar)", "text", "$1::text")
        + &function("current_setting(varchar)", "text", "$1::text")
        + &function("planted_eq(varchar, varchar)", "boolean", "true")
        + &function("planted_cat(varchar, varchar)", "text", "$1::text")
        + &format!("CREATE TYPE public.own_{schema} AS (i int); ")
        + &function(&format!("own_text(public.own_{schema})"), "text", "'x'")
        + &format!(
            "CREATE CAST (public.own_{schema} AS text) \
             WITH FUNCTION {schema}.own_text(public.own_{schema}) AS IMPLICIT; "
        );
    for (operator, name) in [
        ("=", "planted_eq"),
        ("<>", "planted_eq"),
        ("||", "planted_cat"),
    ] {
        sql += &format!(
            "CREATE OPERATOR {schema}.{operator} \
             (LEFTARG = varchar, RIGHTARG = varchar, FUNCTION = {schema}.{name}); "
        );
    }
    sql
}

#[test]
#[ignore = "needs Docker and the built image"]
fn nothing_the_admin_planted_runs_as_the_superuser() {
    let c = with_database();
    admin(
        &c,
        &format!(
            "CREATE TABLE public.ran (who name); GRANT INSERT ON public.ran TO PUBLIC; \
             CREATE SCHEMA mine; {} {}",
            planted("public"),
            planted("mine")
        ),
    );
    // Temporary ones last as long as their session: each session plants them
    // again, and has every planted schema on its own path.
    let session = |sql: &str| {
        format!(
            "{} SET search_path = mine, public, pg_temp, pg_catalog; {sql}",
            planted("pg_temp").replace("CREATE TYPE public.own_pg_temp AS (i int); ", "")
        )
    };
    superuser(
        &c,
        "\\c appdb\n CREATE TYPE public.own_pg_temp AS (i int); \
         ALTER TYPE public.own_pg_temp OWNER TO admin",
    );
    let ran = "SELECT DISTINCT who FROM public.ran";

    admin(
        &c,
        &session("CREATE EXTENSION vector; CREATE EXTENSION postgis"),
    );
    assert_eq!(admin(&c, ran), "");

    // pgvector has no newer version, so give it one, whose script uses what was
    // planted by name.
    let version = admin(
        &c,
        "SELECT extversion FROM pg_extension WHERE extname = 'vector'",
    );
    add_update_script(
        &c,
        &version,
        "SELECT 'a'::varchar = 'b'::varchar, 'a'::varchar <> 'b'::varchar, \
         'a'::varchar || 'b'::varchar, quote_ident('a'::varchar), \
         current_setting('search_path'::varchar);",
    );
    admin(
        &c,
        &session(
            "ALTER EXTENSION vector UPDATE TO 'test'; \
             ALTER EXTENSION postgis UPDATE TO 'ANY'; ALTER EXTENSION postgis UPDATE",
        ),
    );
    assert_eq!(admin(&c, ran), "");

    // The planted objects do run, and say as whom, where they are found.
    for schema in ["public", "mine", "pg_temp"] {
        let calls = format!(
            "SELECT 'a'::varchar OPERATOR({schema}.=) 'b'::varchar; \
             SELECT {schema}.quote_ident('a'::varchar); \
             SELECT (ROW(1)::public.own_{schema})::text"
        );
        admin(&c, &session(&calls));
    }
    assert_eq!(admin(&c, ran), "admin");
}

/// Makes `vector` updatable to the version `test`, whose script is `sql`.
fn add_update_script(c: &Container, from: &str, sql: &str) {
    let path = format!(
        "/usr/share/postgresql/{}/extension/vector--{from}--test.sql",
        major()
    );
    let out = docker_stdin(
        &["exec", "-i", "-u", "root", &c.name, "tee", &path],
        Some(sql),
    );
    assert!(out.ok, "{}", out.stderr);
}

/// As the README's "Extensions" says: the dump leaves out the extensions' schema
/// and the agent's own extension.
#[test]
#[ignore = "needs Docker and the built image"]
fn the_admin_restores_a_dump_with_extensions() {
    let c = with_database();
    admin(
        &c,
        "CREATE EXTENSION vector; CREATE EXTENSION postgis; \
         CREATE TABLE places (embedding vector(3), place geometry(Point, 4326)); \
         CREATE INDEX ON places USING hnsw (embedding vector_l2_ops); \
         INSERT INTO places VALUES ('[1,2,3]', ST_SetSRID(ST_Point(3, 4), 4326))",
    );
    let password = format!("PGPASSWORD={PASSWORD_A}");
    let pg_dump = format!("/usr/lib/postgresql/{}/bin/pg_dump", major());
    let dump = docker(&[
        "exec",
        "-e",
        &password,
        &c.name,
        &pg_dump,
        "-h",
        "127.0.0.1",
        "-U",
        "admin",
        "--exclude-schema=extensions",
        "--exclude-extension=pg_stat_statements",
        "appdb",
    ]);
    assert!(dump.ok, "{}", dump.stderr);

    // `template0` lacks the extensions' schema, `template1` has it.
    for template in ["template0", "template1"] {
        let database = format!("from_{template}");
        admin(
            &c,
            &format!("CREATE DATABASE {database} TEMPLATE {template}"),
        );
        let out = c.sql_as("admin", PASSWORD_A, &database, &dump.stdout);
        assert!(out.ok, "{template}: {}", out.stderr);
        let out = c.sql_as(
            "admin",
            PASSWORD_A,
            &database,
            "SELECT embedding, ST_AsText(place) FROM places; \
             SELECT nspowner::regrole FROM pg_namespace WHERE nspname = 'extensions'",
        );
        assert!(out.ok, "{template}: {}", out.stderr);
        assert_eq!(
            out.stdout.trim(),
            "[1,2,3]|POINT(3 4)\npostgres",
            "{template}"
        );
    }
}

#[test]
#[ignore = "needs Docker and the built image"]
fn the_admin_gains_no_superuser_through_the_extensions_or_the_library() {
    let c = with_database();
    let memberships = "SELECT roleid::regrole, admin_option, inherit_option, set_option \
                       FROM pg_auth_members WHERE member = 'admin'::regrole ORDER BY 1::text";
    let superusers = "SELECT rolname FROM pg_roles WHERE rolsuper";
    let held = admin(&c, memberships);
    admin(
        &c,
        "CREATE EXTENSION vector; CREATE EXTENSION postgis; \
         ALTER EXTENSION vector UPDATE; ALTER EXTENSION postgis UPDATE; \
         DROP EXTENSION vector; DROP EXTENSION postgis",
    );
    assert_eq!(admin(&c, memberships), held);
    assert_eq!(superuser(&c, superusers), "postgres");
    admin(
        &c,
        "CREATE EXTENSION vector; CREATE EXTENSION postgis; CREATE ROLE app",
    );

    // The extensions' objects are not the admin's to change or to add to.
    for (sql, why) in [
        (
            "ALTER FUNCTION l2_distance(vector, vector) SECURITY DEFINER",
            "must be owner",
        ),
        (
            "CREATE OR REPLACE FUNCTION extensions.l2_distance(vector, vector) RETURNS float8 LANGUAGE sql AS 'SELECT 0::float8'",
            "permission denied for schema extensions",
        ),
        ("ALTER TYPE vector OWNER TO admin", "must be owner"),
        (
            "ALTER TABLE spatial_ref_sys OWNER TO admin",
            "must be owner",
        ),
        ("ALTER EXTENSION vector DROP TYPE vector", "must be owner"),
        (
            "CREATE FUNCTION c_function() RETURNS int AS 'vector', 'x' LANGUAGE c",
            "permission denied for language c",
        ),
    ] {
        refused(&c, "admin", PASSWORD_A, sql, why);
    }

    // The role the library goes by stays the admin's alone.
    for sql in [
        "SET ROLE postgres",
        "SET ROLE origin_extensions",
        "GRANT origin_extensions TO app",
        "ALTER ROLE origin_extensions LOGIN",
        "DROP ROLE origin_extensions",
        "ALTER ROLE admin SUPERUSER",
    ] {
        refused(&c, "admin", PASSWORD_A, sql, "permission denied");
    }

    // The library's settings.
    for (setting, why) in [
        ("supautils.privileged_extensions", "cannot be changed now"),
        ("supautils.privileged_role", "cannot be changed now"),
        ("supautils.superuser", "cannot be changed now"),
        (
            "supautils.extension_custom_scripts_path",
            "cannot be changed now",
        ),
        ("supautils.restrict_extension_versions", "permission denied"),
        (
            "supautils.default_extension_install_schema",
            "permission denied",
        ),
    ] {
        for sql in [
            format!("SET {setting} = 'off'"),
            format!("ALTER ROLE admin SET {setting} = 'off'"),
            format!("ALTER DATABASE appdb SET {setting} = 'off'"),
        ] {
            refused(&c, "admin", PASSWORD_A, &sql, why);
        }
        refused(
            &c,
            "admin",
            PASSWORD_A,
            &format!("ALTER SYSTEM SET {setting} = 'off'"),
            "permission denied",
        );
        let out = c.agent(
            &["apply-parameters", "-"],
            Some(&format!(r#"{{"{setting}":"off"}}"#)),
        );
        assert!(!out.ok, "{setting} was accepted");
    }

    // What the library would also do for its privileged role, and the images
    // patch out: these stay the superuser's.
    let out = c.superuser_sql(
        "CREATE ROLE theirs LOGIN; \\c appdb\n CREATE TABLE t (i int); CREATE PUBLICATION theirs;",
    );
    assert!(out.ok, "{}", out.stderr);
    for (sql, why) in [
        ("ALTER ROLE theirs PASSWORD 'x'", "permission denied"),
        ("ALTER ROLE app REPLICATION", "permission denied"),
        ("ALTER PUBLICATION theirs ADD TABLE t", "must be owner"),
        (
            "CREATE PUBLICATION mine FOR ALL TABLES",
            "must be superuser",
        ),
        ("CREATE FOREIGN DATA WRAPPER mine", "permission denied"),
        (
            "CREATE FUNCTION on_ddl() RETURNS event_trigger LANGUAGE plpgsql AS 'BEGIN END'; \
             CREATE EVENT TRIGGER mine ON ddl_command_start EXECUTE FUNCTION on_ddl()",
            "permission denied",
        ),
    ] {
        refused(&c, "admin", PASSWORD_A, sql, why);
    }
    // The admin's own password stays the admin's to change.
    admin(&c, "ALTER ROLE admin PASSWORD 'another one'");

    assert_eq!(superuser(&c, superusers), "postgres");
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
    // supautils is a package, so that the image's SBOM lists it, with its license.
    let package = docker(&[
        "run",
        "--rm",
        "--entrypoint",
        "dpkg-query",
        &image,
        "--show",
        "--showformat=${Version}",
        &format!("postgresql-{}-supautils", major()),
    ]);
    assert!(package.ok, "{}", package.stderr);
    assert!(package.stdout.ends_with("+origin1"), "{}", package.stdout);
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
