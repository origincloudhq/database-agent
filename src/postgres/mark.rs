//! The mark: the time, which the agent's own transaction of every minute
//! writes into the agent's own database, in place of the one before. So data
//! that is restored says by itself up to when it reaches.

use super::client::AGENT_DATABASE;
use super::{PostgresEngine, SQL_TIMEOUT};
use crate::error::Result;

/// One row at most.
const TABLE: &str = "public.mark";

/// The newest mark of the agent's database it is run in, in RFC 3339; no row
/// without one, and also none in a cluster that has no table of the mark yet.
pub(super) const NEWEST: &str = "SELECT to_regclass('public.mark') IS NOT NULL AS marked \\gset\n\
     \\if :marked\n\
     SELECT to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') FROM public.mark;\n\
     \\endif";

impl PostgresEngine {
    /// Makes the table of the mark, in the agent's database.
    pub(super) fn ensure_mark_table(&self) -> Result<()> {
        self.client().exec_in(
            AGENT_DATABASE,
            &format!(
                "CREATE TABLE IF NOT EXISTS {TABLE} (\
                     only_row boolean PRIMARY KEY DEFAULT true CHECK (only_row), \
                     at timestamptz NOT NULL)"
            ),
            false,
            SQL_TIMEOUT,
        )?;
        Ok(())
    }

    /// Commits the time as the mark; a clock that was set back leaves the mark
    /// as it was. `false` when the cluster has no database of the agent's own:
    /// then nothing is written.
    pub(super) fn leave_mark(&self) -> Result<bool> {
        let client = self.client();
        if client.database() != AGENT_DATABASE {
            return Ok(false);
        }
        client.exec(
            &format!(
                "INSERT INTO {TABLE} AS kept (at) \
                 VALUES (date_trunc('second', clock_timestamp())) \
                 ON CONFLICT (only_row) DO UPDATE SET at = greatest(kept.at, excluded.at)"
            ),
            SQL_TIMEOUT,
        )?;
        Ok(true)
    }

    /// The newest mark, in RFC 3339; `None` while there is none.
    pub(super) fn mark(&self) -> Result<Option<String>> {
        let client = self.client();
        if client.database() != AGENT_DATABASE {
            return Ok(None);
        }
        let rows = client.rows(NEWEST, SQL_TIMEOUT)?;
        Ok(rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next()))
    }
}
