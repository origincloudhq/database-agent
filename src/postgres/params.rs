//! The customer's parameters as PostgreSQL's configuration file holds them.

use crate::engine::Parameters;
use crate::error::{Error, Result};

/// Parameters the agent decides. The customer cannot set them: they keep the
/// engine reachable only where it should be, keep the images' known limits
/// worked around, belong to features that come with their own issues, or load
/// code and run commands, which can lock everyone out, the agent included, or
/// ask the machine for what it may not have, so that the engine cannot start.
/// Also what keeps a crash recoverable (`fsync` and the like), and the
/// connections kept for the superuser, which the agent's own sessions need.
const RESERVED: &[&str] = &[
    "archive_cleanup_command",
    "archive_command",
    "archive_library",
    "archive_mode",
    "archive_timeout",
    "cluster_name",
    "config_file",
    "data_directory",
    "data_sync_retry",
    "dynamic_library_path",
    "dynamic_shared_memory_type",
    "extension_control_path",
    "external_pid_file",
    "fsync",
    "full_page_writes",
    "hba_file",
    "hosts_file",
    "hot_standby",
    "huge_page_size",
    "huge_pages",
    "ident_file",
    "include",
    "include_dir",
    "include_if_exists",
    "io_method",
    "jit_provider",
    "listen_addresses",
    "local_preload_libraries",
    "log_destination",
    "log_directory",
    "log_filename",
    "logging_collector",
    "max_replication_slots",
    "max_slot_wal_keep_size",
    "max_wal_senders",
    "oauth_validator_libraries",
    "output_plugin_libraries",
    "password_encryption",
    "port",
    "primary_conninfo",
    "primary_slot_name",
    "recovery_end_command",
    "recovery_min_apply_delay",
    "recovery_target",
    "recovery_target_action",
    "recovery_target_inclusive",
    "recovery_target_lsn",
    "recovery_target_name",
    "recovery_target_time",
    "recovery_target_timeline",
    "recovery_target_xid",
    "restore_command",
    "session_preload_libraries",
    "shared_memory_type",
    "shared_preload_libraries",
    "ssl",
    "ssl_ca_file",
    "ssl_cert_file",
    "ssl_crl_file",
    "ssl_key_file",
    "ssl_passphrase_command",
    "summarize_wal",
    "superuser_reserved_connections",
    "sync_replication_slots",
    "synchronized_standby_slots",
    "synchronous_standby_names",
    "unix_socket_directories",
    "unix_socket_group",
    "unix_socket_permissions",
    "wal_keep_size",
    "wal_level",
];

/// PostgreSQL's developer options, all of them: they are for debugging the
/// server itself, and some delay every connection or damage data.
const DEVELOPER_OPTIONS: &[&str] = &[
    "allow_in_place_tablespaces",
    "allow_system_table_mods",
    "backtrace_functions",
    "composite_type_mismatch",
    "debug_discard_caches",
    "debug_io_direct",
    "debug_logical_replication_streaming",
    "debug_parallel_query",
    "ignore_checksum_failure",
    "ignore_invalid_pages",
    "ignore_system_indexes",
    "jit_debugging_support",
    "jit_dump_bitcode",
    "jit_expressions",
    "jit_profiling_support",
    "jit_tuple_deforming",
    "post_auth_delay",
    "pre_auth_delay",
    "remove_temp_files_after_crash",
    "send_abort_for_crash",
    "send_abort_for_kill",
    "trace_connection_negotiation",
    "trace_notify",
    "trace_sort",
    "wal_consistency_checking",
    "zero_damaged_pages",
];

pub fn validate(parameters: &Parameters) -> Result<()> {
    for (name, value) in parameters {
        let valid_name = !name.is_empty()
            && name.len() <= 63
            && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.'));
        if !valid_name {
            return Err(Error::Invalid(format!("{name:?} is not a parameter name")));
        }
        if RESERVED.contains(&name.as_str()) || DEVELOPER_OPTIONS.contains(&name.as_str()) {
            return Err(Error::Invalid(format!(
                "{name} is set by the agent and cannot be changed"
            )));
        }
        if value.chars().any(char::is_control) {
            return Err(Error::Invalid(format!(
                "the value of {name} holds a control character"
            )));
        }
    }
    Ok(())
}

/// A value as a quoted string of the configuration file: a quote is doubled,
/// a backslash is an escape there and is doubled too.
pub fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

pub fn render(parameters: &Parameters) -> String {
    let mut out = String::from("# The customer's parameters, written by origin-database-agent.\n");
    for (name, value) in parameters {
        out.push_str(&format!("{name} = {}\n", quote(value)));
    }
    out
}

/// Reads what `render` wrote.
pub fn parse(text: &str) -> Parameters {
    let mut out = Parameters::new();
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(" = '") else {
            continue;
        };
        let Some(quoted) = rest.strip_suffix('\'') else {
            continue;
        };
        let mut value = String::new();
        let mut chars = quoted.chars().peekable();
        while let Some(c) = chars.next() {
            match (c, chars.peek()) {
                ('\\', Some('\\')) | ('\'', Some('\'')) => {
                    value.push(c);
                    chars.next();
                }
                _ => value.push(c),
            }
        }
        out.insert(name.to_owned(), value);
    }
    out
}

/// The names whose value differs between `old` and `new`, in either direction.
pub fn changed(old: &Parameters, new: &Parameters) -> Vec<String> {
    let mut names: Vec<String> = old
        .keys()
        .chain(new.keys())
        .filter(|k| old.get(*k) != new.get(*k))
        .cloned()
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(items: &[(&str, &str)]) -> Parameters {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn render_and_parse_round_trip() {
        let params = p(&[
            ("log_line_prefix", "it's \\ %m "),
            ("max_connections", "200"),
            ("work_mem", "8MB"),
        ]);
        assert_eq!(parse(&render(&params)), params);
    }

    #[test]
    fn rejects_the_agents_own_parameters_and_bad_names() {
        assert!(
            validate(&p(&[
                ("max_connections", "200"),
                ("pg_stat_statements.max", "5000")
            ]))
            .is_ok()
        );
        for bad in [
            "listen_addresses",
            "shared_preload_libraries",
            "dynamic_shared_memory_type",
            "include_dir",
            "session_preload_libraries",
            "local_preload_libraries",
            "dynamic_library_path",
            "ssl_passphrase_command",
            "pre_auth_delay",
            "post_auth_delay",
            "fsync",
            "full_page_writes",
            "data_sync_retry",
            "superuser_reserved_connections",
        ] {
            assert!(validate(&p(&[(bad, "x")])).is_err(), "{bad}");
        }
        for bad in ["", "Max", "a b", "a;b", "1abc", "x'y"] {
            assert!(validate(&p(&[(bad, "x")])).is_err(), "{bad}");
        }
        assert!(validate(&p(&[("work_mem", "1\n2")])).is_err());
    }

    #[test]
    fn changed_names_both_directions() {
        let old = p(&[("a", "1"), ("b", "2")]);
        let new = p(&[("b", "3"), ("c", "4")]);
        assert_eq!(changed(&old, &new), ["a", "b", "c"]);
        assert!(changed(&old, &old).is_empty());
    }
}
