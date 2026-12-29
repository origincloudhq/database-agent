//! The engine's counters and connections, and the database of the agent's own,
//! which tells the platform's sessions from the customer's.

use super::client::AGENT_DATABASE;
use super::{PostgresEngine, SQL_TIMEOUT};
use crate::error::{Error, Result};
use crate::files;
use crate::log;
use crate::measure::{Counter, EngineReading, Sample};
use std::fs;
use std::time::Duration;

/// Said at the end of a session in another database, so that what the session
/// counted is in the statistics when it ends, before the run begins.
pub(super) const FLUSH_STATISTICS: &str = "SELECT pg_stat_force_next_flush();";

impl PostgresEngine {
    /// Makes the database of the agent's own, which only the superuser can
    /// connect to, and has the agent's sessions there from then on.
    pub(super) fn ensure_agent_database(&self) -> Result<()> {
        let client = self.client();
        let marker = client.agent_database_marker();
        // The superuser's owner is the bootstrap role, 10: no one else's
        // database of this name is taken over.
        let found = client.exec_in(
            "postgres",
            &format!(
                "SELECT datdba = 10 FROM pg_database WHERE datname = '{AGENT_DATABASE}';\n\
                 {FLUSH_STATISTICS}"
            ),
            false,
            SQL_TIMEOUT,
        )?;
        match found.lines().find(|l| !l.is_empty()) {
            Some("t") => {}
            None => {
                // No one gets in before PUBLIC's right to connect is revoked.
                client.exec_in(
                    "postgres",
                    &format!(
                        "CREATE DATABASE {AGENT_DATABASE} TEMPLATE template0 ALLOW_CONNECTIONS false;\n\
                         {FLUSH_STATISTICS}"
                    ),
                    false,
                    SQL_TIMEOUT,
                )?;
            }
            Some(_) => {
                log::info(&format!(
                    "the database {AGENT_DATABASE} is not the agent's: it is left alone, and \
                     transactions and connections are not measured"
                ));
                return match fs::remove_file(&marker) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        Err(Error::io(format!("remove {}", marker.display()))(e))
                    }
                    _ => Ok(()),
                };
            }
        }
        client.exec_in(
            "postgres",
            &format!(
                "REVOKE ALL ON DATABASE {AGENT_DATABASE} FROM PUBLIC;\n\
                 ALTER DATABASE {AGENT_DATABASE} ALLOW_CONNECTIONS true;\n\
                 {FLUSH_STATISTICS}"
            ),
            false,
            SQL_TIMEOUT,
        )?;
        self.ensure_mark_table()?;
        files::write_atomic(
            &marker,
            "The agent's sessions are in a database of its own.\n",
        )
    }

    /// The counters of each source, and the customer's open connections. In one
    /// statement: after a crash inside the engine only `pg_stat_io` says that
    /// the statistics began again, and then every database's row did.
    pub fn statistics(&self, timeout: Duration) -> Result<EngineReading> {
        let client = self.client();
        let apart = client.database() == AGENT_DATABASE;
        let mut sql = String::from(
            "SELECT 'io', concat_ws('/', backend_type, object, context), \
                    extract(epoch FROM stats_reset), coalesce(read_bytes, 0), \
                    coalesce(write_bytes, 0) + coalesce(extend_bytes, 0) \
             FROM pg_stat_io",
        );
        // Without a database of its own, the agent cannot tell its sessions
        // from the customer's: what counts them is left out.
        if apart {
            sql.push_str(&format!(
                " UNION ALL \
                 SELECT 'db', datid::text, extract(epoch FROM stats_reset), \
                        xact_commit + xact_rollback, sessions \
                 FROM pg_stat_database WHERE datname IS DISTINCT FROM '{AGENT_DATABASE}' \
                 UNION ALL \
                 SELECT 'open', '', NULL, count(*), 0 FROM pg_stat_activity \
                 WHERE backend_type = 'client backend' AND datid IS NOT NULL \
                   AND datname <> '{AGENT_DATABASE}'"
            ));
        }
        parse(&client.rows(&sql, timeout)?)
    }
}

fn parse(rows: &[Vec<String>]) -> Result<EngineReading> {
    let unreadable = || Error::Engine("the statistics are not as expected".into());
    let mut reading = EngineReading::default();
    let io_reset = rows
        .iter()
        .filter(|r| r.first().is_some_and(|kind| kind == "io"))
        .filter_map(|r| r.get(2))
        .max()
        .cloned()
        .unwrap_or_default();
    for row in rows {
        let [kind, source, reset, first, second] = &row[..] else {
            return Err(unreadable());
        };
        let number = |text: &str| text.parse::<u64>().map_err(|_| unreadable());
        let counters = match kind.as_str() {
            "io" => [Counter::ReadBytes, Counter::WriteBytes],
            "db" => [Counter::Transactions, Counter::NewConnections],
            "open" => {
                reading.open_connections = Some(number(first)?);
                continue;
            }
            _ => return Err(unreadable()),
        };
        for (counter, value) in counters.into_iter().zip([first, second]) {
            reading.samples.push(Sample {
                counter,
                source: source.clone(),
                value: number(value)?,
                epoch: format!("{io_reset}/{reset}"),
            });
        }
    }
    Ok(reading)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_databases_row_is_reset_when_pg_stat_io_is() {
        let row = |fields: [&str; 5]| fields.map(str::to_owned).to_vec();
        let read = |io_reset: &str| {
            parse(&[
                row([
                    "io",
                    "client backend/relation/normal",
                    io_reset,
                    "8192",
                    "0",
                ]),
                row(["db", "5", "", "10", "2"]),
                row(["open", "", "", "3", "0"]),
            ])
            .unwrap()
        };
        let before = read("1.5");
        assert_eq!(before.open_connections, Some(3));
        assert_eq!(before.samples.len(), 4);
        let after = read("2.5");
        for (a, b) in before.samples.iter().zip(&after.samples) {
            assert_ne!(a.epoch, b.epoch);
        }
        assert!(parse(&[row(["db", "5", "", "x", "2"])]).is_err());
    }
}
