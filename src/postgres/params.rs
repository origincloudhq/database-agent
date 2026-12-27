//! The customer's parameters as PostgreSQL's configuration file holds them.

use crate::engine::Parameters;
use crate::error::{Error, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// The customer's parameters of each major version, from the files the image
/// ships: names, each with the context `pg_settings` gives it (`postmaster`
/// takes effect after a restart, the others through a reload). Every other name
/// is refused. A parameter is added only after PostgreSQL's documentation says
/// what it can break (README, "The parameter allowlist").
const ALLOWLISTS: &[(u32, &str)] = &[
    (18, include_str!("../../images/parameters-18.json")),
    (19, include_str!("../../images/parameters-19.json")),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowlistFile {
    major: u32,
    parameters: BTreeMap<String, String>,
}

pub struct Allowlist {
    major: u32,
    names: BTreeSet<String>,
}

impl Allowlist {
    pub fn of(major: u32) -> Result<Self> {
        let refused = |why: String| {
            Error::Config(format!(
                "the parameter allowlist of PostgreSQL {major}: {why}"
            ))
        };
        let (_, text) = ALLOWLISTS
            .iter()
            .find(|(m, _)| *m == major)
            .ok_or_else(|| refused("there is none".into()))?;
        let file: AllowlistFile = serde_json::from_str(text).map_err(|e| refused(e.to_string()))?;
        if file.major != major {
            return Err(refused(format!("its file is of version {}", file.major)));
        }
        Ok(Self {
            major,
            names: file.parameters.into_keys().collect(),
        })
    }

    pub fn allows(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub fn validate(&self, parameters: &Parameters) -> Result<()> {
        for (name, value) in parameters {
            if !self.allows(name) {
                return Err(Error::Invalid(format!(
                    "{name:?} is not on the allowlist of parameters for PostgreSQL {}",
                    self.major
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

    fn refused(major: u32, name: &str) -> String {
        Allowlist::of(major)
            .unwrap()
            .validate(&p(&[(name, "1")]))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn only_allowlisted_names_are_accepted() {
        for major in [18, 19] {
            let list = Allowlist::of(major).unwrap();
            assert!(
                list.validate(&p(&[
                    ("max_connections", "200"),
                    ("pg_stat_statements.max", "5000")
                ]))
                .is_ok()
            );
            for bad in [
                // The agent's own, and what a denylist once had to name.
                "listen_addresses",
                "shared_preload_libraries",
                "superuser_reserved_connections",
                "fsync",
                "full_page_writes",
                "pre_auth_delay",
                "supautils.privileged_extensions",
                "supautils.privileged_role",
                "supautils.superuser",
                "supautils.extension_custom_scripts_path",
                "log_transaction_sample_rate",
                "debug_print_parse",
                // Unknown, and not names at all.
                "no_such_parameter",
                "pg_stat_statements.nope",
                "",
                "Work_mem",
                "a\nb",
            ] {
                let e = refused(major, bad);
                assert!(e.contains(&format!("{bad:?}")), "{e}");
                assert!(e.contains("allowlist"), "{e}");
            }
            let value = list.validate(&p(&[("work_mem", "1\n2")]));
            assert!(value.is_err());
        }
    }

    #[test]
    fn each_major_has_its_own_list() {
        let new = p(&[("log_autoanalyze_min_duration", "1s")]);
        assert!(Allowlist::of(19).unwrap().validate(&new).is_ok());
        assert!(refused(18, "log_autoanalyze_min_duration").contains("PostgreSQL 18"));
        assert!(Allowlist::of(17).is_err());
    }

    /// Nothing on a list may make the server write statements with their values
    /// to its log.
    #[test]
    fn no_list_holds_statement_logging() {
        for major in [18, 19] {
            let list = Allowlist::of(major).unwrap();
            for name in [
                "log_statement",
                "log_min_duration_statement",
                "log_min_duration_sample",
                "log_statement_sample_rate",
                "log_min_error_statement",
                // Above terse, an error's CONTEXT, QUERY and DETAIL lines.
                "log_error_verbosity",
                // From debug2 on, the text of every statement parsed.
                "log_min_messages",
                "log_parameter_max_length",
                "log_parameter_max_length_on_error",
                "debug_print_plan",
            ] {
                assert!(!list.allows(name), "{major}: {name}");
            }
        }
    }

    #[test]
    fn changed_names_both_directions() {
        let old = p(&[("a", "1"), ("b", "2")]);
        let new = p(&[("b", "3"), ("c", "4")]);
        assert_eq!(changed(&old, &new), ["a", "b", "c"]);
        assert!(changed(&old, &old).is_empty());
    }
}
