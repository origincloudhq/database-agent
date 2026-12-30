# origin-database-agent

The agent of Origin Cloud's managed databases, and the engine images it ships in.

A managed database runs on an instance of its own, launched from the container OS
(`origin-linux-13-container`), whose one container
[container-supervisor](https://github.com/origincloudhq/container-supervisor) runs.
That container is an **engine image**: the database engine, a few extensions, the
backup tool [WAL-G](https://github.com/wal-g/wal-g), and this repository's agent. The
agent is the container's process 1. It runs the engine, reads from the managed
database service how the engine should be, and reports how it is.

The service and its reconciler are not part of this repository. The agent is, because
it runs next to customers' data: anyone can read what it does.

## Status

The agent is built in parts. Built are the `Engine` interface with its PostgreSQL
implementation (`initialize`, `start`, `stop`, `apply_parameters`, `set_admin_hash`,
`status`, `set_certificate`, `serves_certificate`, `measure`, `backup`, `restore`), the
client of the database service, [backups and restore](#backups-and-restore), the
[restore test](#restore-test) that restores a backup only to check it, and the
images for PostgreSQL 18 and 19. This is version 0.4.1; it fixes a bug of 0.4.0, where
archiving the log could stay stuck after a kill while a segment was uploaded. The other
methods of the interface (`configure_replication`, `promote`, `rejoin`, `upgrade_major`)
are declared and answer "not implemented yet". Without a service configured, a
configuration file and a few commands drive the agent, and nothing is backed up.

## What the agent does

- **Runs the engine as the container's process 1.** It initializes the data directory,
  starts PostgreSQL, keeps it running, and reaps what the engine leaves behind. If the
  engine dies without being asked, the agent exits with a non-zero code, and the
  supervisor restarts the container: an unplanned stop is an ordinary crash recovery.
  An engine that was killed leaves its lock files, and the PID in them may be a
  process's again in the next container. The agent removes them before it starts
  the engine, unless a process of the engine still works in the data directory.
  It also holds an exclusive `flock` on `origin-agent.lock` in the data directory,
  which the engine's processes inherit: while another engine holds it, the agent
  removes nothing and does not start an engine, and says whether that engine runs
  in its own container. It waits 10 seconds for
  the lock before it decides that, as the processes of an engine that was just
  killed take a moment to end. The kernel releases it
  when the last process of the engine ends. A file system that does not share
  `flock` between the hosts that mount it (some network and FUSE ones) gets no
  protection from it.
- **Stops the engine itself.** On `SIGTERM` (what the supervisor sends) it writes a
  checkpoint, so that little is left to write within the grace period, then asks
  PostgreSQL for a fast shutdown (`SIGINT`): sessions are ended, so an open connection
  does not hold the stop up. The grace period is 25 seconds
  (`ORIGIN_DB_STOP_GRACE_SECS`) of the 30 the supervisor gives; if it runs out, the
  agent asks for an immediate shutdown and the next start recovers.
- **Initializes repeatably.** The data lives on the volume mounted at
  `/var/lib/postgresql`, as `<major>/data`. `initdb` works in `<major>/data.initializing`
  and the finished cluster is *renamed* into `data`, so `data` is a complete cluster or
  does not exist. The agent can be killed at any step; the next start removes the
  unfinished cluster and begins again, or finds the cluster and starts it unchanged. It
  never initializes over a cluster, and refuses a `data` directory that is not one.
  Everything else (configuration, the admin role, extensions) is written or checked on
  every start. It makes no new cluster on a volume that holds one of another major
  version: a wrong image fails to start instead of serving an empty database.
- **Keeps the superuser for itself.** The customer's *admin* user can create roles and
  databases and read statistics (`CREATEROLE CREATEDB`, member of `pg_monitor`). It is
  no superuser; it can create [the images' extensions](#extensions). The `postgres` superuser is reachable only over the container's local
  socket (`/run/postgresql`), by the agent's OS user; `pg_hba.conf` rejects it over the
  network.
- **Takes no network connection without TLS.** `pg_hba.conf` has only `hostssl` lines
  that let anyone in, TLS is 1.2 or later, and clients log in with a password
  (SCRAM-SHA-256). No setting, parameter or configuration of the agent changes that; see
  [TLS](#tls). The agent's own sessions use the local socket.
- **Takes the admin password only as a hash.** A SCRAM-SHA-256 verifier
  (`SCRAM-SHA-256$4096:<salt>$<StoredKey>:<ServerKey>`). Anything else is refused. The
  hash is never logged: nothing the agent's own sessions do is written to the server's
  log, they are not in the activity view or `pg_stat_statements`, and an error of the
  password statement says nothing of its text. The tests check that no log line and no
  statistics view holds it, with the customer's most talkative settings.
- **Is not stopped by the customer's settings.** Its sessions turn off read-only
  transactions and the statement, lock and transaction timeouts, and run at `read committed`.
- **Applies parameters under PostgreSQL's own names** (`max_connections`). It checks them
  with the engine (`postgres -C`) before they stay, writes them to
  `conf.d/20-parameters.conf`, reloads, and says which parameters took effect through
  the reload and which wait for a restart. A refused change leaves the previous file.
  The change is checked before it replaces the file. The reload is a signal to the
  engine, sent whether or not it answers, so it needs no session. It also refuses what a
  start would refuse only later: no connection left beside the reserved ones, or more
  shared memory than 80% of the instance's. Refused parameters in the configuration file
  are logged at the start, and the engine starts with the last accepted ones.
  A customer sets only the parameters on the allowlist of the engine's major version
  (below). Every other name is refused with its name in the message, and one found in
  `20-parameters.conf` at a start is removed from it. What the agent sets itself
  (`listen_addresses`, `shared_preload_libraries`, the log destination and the like) is
  not on the list. `superuser_reserved_connections` is not either: the agent's own
  sessions use those slots when the customer's have taken all others. The settings of
  supautils (`supautils.*`) are the agent's too.
  Parameters are checked when they change. After a move to a smaller instance, one
  accepted before, such as a large `shared_buffers`, can keep the engine from starting
  until it is changed.
- **Backs the database up** to the location the database service names, and restores a
  new one from another's ([backups and restore](#backups-and-restore)).
- **Checks the backup location at the start.** With a `backup` in the configuration, and
  none from the service yet, it
  uploads one small object with WAL-G (`origin-database-agent/start-up-check`) before the
  engine accepts writes. A failure is logged and the engine starts all the same. Every
  call of WAL-G is ended after 20 seconds (`ORIGIN_DB_WALG_TIMEOUT_SECS`).
- **Derives defaults from the instance.** `shared_buffers` (25% of the memory),
  `effective_cache_size`, `maintenance_work_mem`, `work_mem`, `max_connections`, the
  worker and WAL sizes: see `src/postgres/defaults.rs`. The customer's parameters
  override them.

### Known limits of the container OS, worked around

- `/dev/shm` is 64 MiB: the agent sets `dynamic_shared_memory_type = mmap`. The tests
  run with a 64 MiB `/dev/shm`.
- The supervisor's stop signal is `SIGTERM` and its grace period 30 seconds: see above.

## The parameter allowlist

`images/parameters-18.json` and `images/parameters-19.json` name the parameters a
customer can set, each with its `context` as `pg_settings` gives it: `postmaster` takes
effect after a restart, the others through a reload. The agent is built with these files,
and each image carries its own at `/usr/share/origin-database-agent/parameters-<major>.json`,
so that the service's list can be checked against it.

The lists hold common tuning parameters: memory, connections, timeouts, autovacuum,
checkpoints and WAL size, the planner, parallelism, logging and statistics, the default
isolation level of transactions and the recording of commit times. They hold
no setting that logs statements for being run or slow (`log_statement`,
`log_min_duration_statement`, sampling, `debug_print_*`), none that logs bound values
(`log_parameter_max_length*`), not `log_min_error_statement` or `log_error_verbosity`, and
not `log_min_messages`, which from `debug2` on logs the text of every statement parsed.

The agent sets two of these itself, for every major version, and the customer cannot change
them: `log_min_error_statement = panic` and `log_error_verbosity = terse`. The platform
collects the engine's log, and a statement can carry a password. PostgreSQL's defaults
write the text of a failed statement there: a failed `ALTER ROLE ... PASSWORD '...'`
(a typo in the role's name is enough) would leave the password in plain text. `panic`
drops the `STATEMENT:` line. The statement would still be in the `CONTEXT:` line of a
failure inside a function or `DO` block, in the `QUERY:` line of a syntax error in
`EXECUTE`, and in the `DETAIL:` of a deadlock, which `terse` drops. The price is that the
log has no `DETAIL`, `HINT` or `CONTEXT` lines at all: a customer sees what failed, but
not which statement, and gets less to diagnose it with. An error's own message stays, and
where it quotes a literal of the statement (`invalid input syntax for type integer:
"..."`), the literal is in the log: no setting prevents that.

`log_lock_waits`, `log_lock_failures` and `log_temp_files` are on the lists. Under these
two settings their messages name the process, the lock or the file, not the statement.

`max_prepared_transactions` is on the lists with the memory settings. An abandoned
prepared transaction holds its locks and holds back vacuum. While one is open, the value
must stay at least the number of open ones, or the engine does not start until it is set
again.

Version 0.1.0 accepted more names than the lists hold, such as `search_path`, `TimeZone`,
`synchronous_commit` and `log_min_messages`, and version 0.2.0 accepted `log_error_verbosity`.
The first start of a later version removes them from `20-parameters.conf`, and says so in the
log.

To add a parameter:

1. Read what PostgreSQL's documentation says it can break: whether it can keep the engine
   from starting, lock out the agent or the customer, lose data, run code, or log values.
2. Add it, with its context, to the file of each major that has it: one change in this
   repository. The image tests check the names and contexts against the engine.
3. After the release with it, add it to the service's list.

## The database service

With `service.endpoint` in the configuration (`https` only, checked against the image's
CA certificates, no redirect followed, no proxy used), a thread of the agent:

- **gets the instance's token** from the metadata service
  (`service.metadata_endpoint`, by default `http://169.254.169.254`), for the audience
  `origincloud:database-agent`, and gets a new one when less than a minute of its five is
  left. It is kept in memory only and never logged.
- **reads the desired state** (`GET /v1/agent/desiredState`) and **reports**
  (`POST /v1/agent/reports`) every 15 seconds, and reports at once (at most every two
  seconds) when the engine's state or health, the administrator's password or the
  certificate changes, and once more when the agent stops.
  After a failure it backs off from 1 second to 60, with jitter, and waits as long as
  `Retry-After` asks. A report the service refuses as invalid or too large is logged and
  not sent again unchanged.

What the agent does with it:

- The desired `parameters` are the customer's whole set; the file's `parameters` are not
  read. A changed one is applied, or named in `pending_restart` until the engine restarts.
  If the set is refused (a name that is not on the allowlist, a value the engine does not take),
  the engine keeps the last accepted one and is reported `degraded`. An error names the
  parameter, never its value.
- The **first start of a new data directory waits** for a desired state for this image's
  engine and major version. An existing one starts with the parameters last accepted,
  service or not.
- A refusal, an outage or an answer that cannot be read never stops or changes a running
  engine. A desired state for another major version changes nothing; one for another
  engine changes nothing and gets no report.
- `health` is `healthy`, `degraded` (running, but not as desired, or the agent cannot ask
  it; also while it serves no valid certificate, or has not set the administrator's
  password the service names) or `unavailable` (not running).
- The desired `admin` (user, `password_version`, SCRAM-SHA-256 verifier) is the
  administrator's password. Only the version says whether it changed. A verifier is set
  once the engine takes writes, also over a password changed with SQL or restored from a
  backup; open connections stay. The agent then reports the version as
  `admin_password_version` and names it in the query of its next reads, so that the
  service leaves the verifier out. The verifier is kept in memory until the engine has
  it, and is in no log, report or statistics view. Once the service's password has been
  set, the configuration file's is not set again, also at a start that cannot reach the
  service (`/var/lib/postgresql/admin-from-service` records it).
- The desired `backup_location` is where the database is backed up to, `backups` are the
  base backups to take, and `restore` is what a new database is filled from
  ([backups and restore](#backups-and-restore)). `restore_test` makes the instance test a
  backup instead of running a database ([restore test](#restore-test)).
- While the desired state has no `admin`, the administrator's password comes from the
  configuration file.

### Measurements

The report every 15 seconds says what was measured, as `measurements`, for the customer's
metrics. It holds the names below, integers and `run`, a random UUID: no name of a
database, role, table or host, and no text of a statement or of the engine's.

| Counter, since the run began | Counts | From |
| --- | --- | --- |
| `transactions` | Those that ended, committed or rolled back | `pg_stat_database`: `xact_commit + xact_rollback` |
| `new_connections` | Connections that logged in | `pg_stat_database`: `sessions` |
| `failed_logins` | Attempts the engine refused because of who asked or how (`SQLSTATE` class 28) | the engine's log |
| `read_bytes` | Read by the engine from its data and log files | `pg_stat_io`: `read_bytes` |
| `write_bytes` | Written by the engine to its data and log files | `pg_stat_io`: `write_bytes + extend_bytes` |
| `cpu_milliseconds` | CPU time the node used, over all its CPUs | `/proc/stat`: `user + nice + system + irq + softirq` |
| `disk_read_bytes`, `disk_write_bytes` | Read from and written to the data volume's device | `/proc/diskstats` |

| Level, now | Is | From |
| --- | --- | --- |
| `storage_used_bytes` | In use on the data volume, the engine's log and temporary files included | `statvfs` |
| `open_connections` | Connections logged in, busy or idle | `pg_stat_activity` |

- **The platform's sessions are not counted.** The agent and the backup use a database of
  their own, `origin_agent`, which only the superuser can connect to; the agent makes it at
  a start. It is left out of `transactions`, `new_connections` and `open_connections`.
  Tools that connect to every database have to skip it. If a database of that name is
  there already and is not the superuser's, the agent leaves it alone, and those three
  are not measured.
- **The engine's own upkeep counts** where the engine does not tell it apart, such as
  autovacuum's transactions and checkpoints. The CPU time, the disk's traffic and the
  storage in use are the whole node's.
- **A run begins with the agent,** with every counter at 0. The agent adds what each
  database's row, each row of `pg_stat_io` and each system counter grew by, so that a
  dropped database or a crash inside the engine makes no counter fall. What was counted
  and not reported when the agent ends is lost: a counter may be too low, not too high.
- **A measurement is asked for ahead of its report** and has 5 seconds. What is not there
  by then is left out, never sent as 0. While the engine does not run, the node's are
  measured alone. A report that would pass 16 KiB is sent without them.
- **What the engine did while the agent set it up is in no counter,** the failed logins of
  that time neither: the engine's counting begins when the database first runs.
- **The engine's log passes through the agent** on its way to the container's output
  (not in a [restore test](#restore-test)). Its
  lines begin with the time, the process and the `SQLSTATE`, then, for a session, what it
  is doing in brackets and `user@database`. A failed login is a line of class 28 of a
  session in `[authentication]` or `[startup]`; the agent counts it and keeps nothing else
  of a line. A user or database name with a line break in it can forge a line and so add
  to the count, which is the database's own.

PostgreSQL's own log, which shares the container's output, names a parameter's new value
when it reloads (`parameter "work_mem" changed to "8MB"`). The agent's lines do not.

### TLS

The engine serves a certificate the service signed (`POST /v1/agent/certificates`):

- **The key is made on the instance and never leaves it:** ECDSA P-256. The service gets a
  signing request with an empty subject, and sets the name and the lifetime itself.
- **Kept** with the chain and the time of its renewal in one file,
  `/var/lib/postgresql/tls/server.pem`, readable by the engine's user alone, outside the
  data directory: a restart serves it at once, also while the service cannot be reached,
  and no backup holds the key.
- **Asked for** as soon as the agent has no usable one, and from the time of renewal on with
  a new key, with a backoff of its own: a certificate that cannot be had holds up neither
  reads nor reports.
- **Renewed on its own dates.** The expiry the agent reports is the certificate's
  `notAfter`; the service's `expires_at` is not read. An issued certificate that has
  expired, or that starts more than 5 minutes ahead of the instance's clock, is refused.
  The service's `renew_after` is kept between 5 minutes from now and 24 hours before the
  expiry (the 5 minutes win for a certificate that lives shorter than that), and a stored
  certificate is renewed 24 hours before its expiry at the latest, whatever its file says.
- **Loaded without a restart.** A handshake with the engine shows that it serves the new
  one, and only then is its expiry reported. When the engine does not take it, or it cannot
  be put in place, the one before is put back.
- **Kept through a failed start.** When the engine does not start and its log does not
  blame the certificate or key, it is tried once more as it is. An engine that still does
  not start is started without TLS, so without network connections, and another
  certificate is asked for. The pair is removed when the engine said it cannot load it,
  and moved to `tls/server.pem.bad` otherwise, until a new certificate is served.
- **Before the first certificate** the engine runs and refuses every network connection:
  the agent never makes a certificate of its own. After one expired, the engine still
  serves it, so clients that verify it refuse it.

TLS 1.2 is offered with authenticated encryption only (`ssl_ciphers`):
`ECDHE-ECDSA-AES128-GCM-SHA256`, `ECDHE-ECDSA-AES256-GCM-SHA384` and
`ECDHE-ECDSA-CHACHA20-POLY1305`. TLS 1.3 keeps PostgreSQL's suites, which all are.

A client verifies the server with `sslmode=verify-full` against the service's authorities.
Without a database service, no certificate is asked for: network connections work only
with one already in that file.

The agent's TLS is [rustls](https://github.com/rustls/rustls) with
[graviola](https://github.com/ctz/graviola): no C compiler is needed, and the build stays
reproducible. It needs an `x86_64` CPU with AES, AVX2, ADX and BMI2 (most since about
2014); on another, an agent with a service configured does not start.

## Backups and restore

A database is backed up into a bucket of its own, which the database service names. Two
things together are its backup: the engine's log, [archived
continuously](#continuous-archiving), and the [base backups](#base-backups) the service
asks for. From them a new database is [restored](#restore), as it was when a base backup
ended or at a later point in time that the archived log reaches. The agent does both with
[WAL-G](https://github.com/wal-g/wal-g).

The service decides when a base backup is taken, how long anything is kept and when it is
removed. The agent never deletes an object. It has WAL-G encrypt nothing: encryption at
rest is the bucket's. Backups do not change the report's `health`: the service judges them
by the report's `archive`, `backups` and `restore`.

| Prefix of the bucket | Holds |
| --- | --- |
| `log/` | The continuous archive |
| `scheduled/{id}/` | One base backup of the kind `scheduled` |
| `on-demand/{id}/` | One base backup of the kind `on_demand`, and the log it needs to be restored alone |
| `agent/` | What the agent writes to check the location before a base backup |

### Continuous archiving

The desired state's `backup_location` names the database's bucket: `endpoint` (`https`
only), `region` and `bucket`. It holds no secret. [WAL-G](https://github.com/wal-g/wal-g)
asks the metadata service for the instance's own credentials; the agent passes it none and
writes none down. They need to read, write and list objects, and nothing else: the agent
deletes no object.

- **The location stays.** It is kept on the volume
  (`/var/lib/postgresql/backup-location.json`), so archiving goes on after a restart, while
  the service cannot be reached, and when a later answer leaves the field out. Nothing turns
  it off. Another `bucket` is not used and is reported as `location_changed`; `endpoint` and
  `region` may change. Once the service has named a location, the configuration file's
  `backup` is not read.
- **Without a restart.** `archive_mode` is always on, and the engine's `archive_command` is
  the agent (`archive-segment`), which does nothing while there is no location.
- **Every minute a segment is closed,** on an idle database too: the agent commits a small
  transaction of its own, in no database of the customer's, and switches to the next
  segment.
- **That transaction leaves a mark:** it writes the time into `origin_agent`, the agent's own
  database, which no customer can connect to, in place of the mark before. A mark never goes
  back: a clock set back leaves it as it was. So restored data says by itself up to when it
  reaches. A database of that name that is not the superuser's is left alone, and there is
  no mark.
- **Under `log/`** of the bucket, as WAL-G names it. A segment that is there with the same
  content counts as archived. An object that is byte for byte the start of what WAL-G would
  upload for the file, as an upload that did not finish would leave, is replaced: it holds
  nothing that what replaces it does not. Any other object, also one that cannot be read
  back, is never overwritten (`log_conflict`): the engine keeps the segment, and archiving
  waits until someone moves the object away. Where archiving or a backup fails, the agent's log
  holds the end of WAL-G's error output, without the bucket's name and credentials.
- **Failing storage never stops the engine** and holds up no commit and no report. One
  segment has 60 seconds (`ORIGIN_DB_WALG_SEGMENT_TIMEOUT_SECS`), then WAL-G is ended with
  everything it started. While the engine stops, pushes end in time for the stop. The engine
  keeps what is not archived and tries again without end, so the log grows on the volume;
  the agent never drops a segment to make room.
- **A volume without a data directory** gets no new empty database while `log/` holds
  something: the data is missing, not new. The agent starts no engine and reports
  `data_missing`. While it cannot list `log/`, it waits. The check knows only what was
  archived.

The report has, once there is a location, `archive`:

| Field | Is |
| --- | --- |
| `restorable_until` | The last full second before the newest of the agent's own transactions that is archived with every segment before it. Left out until there is one since the agent started |
| `backlog_bytes` | The size of the closed segments that are not archived yet |
| `backlog_since` | When the oldest of them was closed; left out without one |
| `reason` | Why the last attempt failed: `storage_unreachable`, `storage_refused`, `log_conflict` or `internal`. `location_changed` and `data_missing` are reported as long as they hold, instead of any other |

No report has the name of a bucket, a credential or text of WAL-G's or the engine's, and
the agent's log has neither of the first two.

### Base backups

The service asks for every base backup, in the desired state's `backups`: an `id`, the
`kind` (`scheduled` or `on_demand`) and `give_up_at`. The agent has no schedule of its own.
It takes at most 8, one after another in the order given, with WAL-G's `backup-push --full`,
into a WAL-G prefix of the backup's own: `scheduled/{id}/` or `on-demand/{id}/`.

- **An id is taken once.** Before an attempt the agent reads the backup's `backup.json`. If
  it is there, the backup is complete and is only reported, so neither a repeat nor a restart
  takes it again, and nothing is remembered on the instance. An interrupted one is started
  over under the same id; what the earlier attempt left there belongs to no backup.
- **Before the attempt** a small object is written to `agent/`, so that a location that
  cannot be reached is found in seconds.
- **`complete` comes after every check**, in this order: WAL-G ended well; the backup is a
  full one of this engine's cluster; every part is there and not empty (those WAL-G's list
  of files names, the one with `pg_control`, and the sentinel); every segment of the log
  from its start to its end is in `log/`; for `on_demand`, those segments and the
  timeline's history file are copied into the backup's own prefix, so that it can be
  restored from there alone. Last, `backup.json` is written and read back. It also says
  which cluster the backup is of (`cluster`, for PostgreSQL the system identifier) and the
  newest mark when the engine began it (`mark`). That the engine
  starts from the backup is not checked: only a restore shows it.
- **A failed attempt is repeated**, after 1 second and then twice as long each time, at most
  a minute, until `give_up_at`. Then the backup is `failed`, with the reason of the last
  attempt, or `timed_out`. A backup that waits for its next attempt holds up those after
  it. One whose `give_up_at` passes while another is being taken is reported `failed` only
  when that attempt ends. While another bucket is named (`location_changed`), or the data
  is missing, every backup asked for is `failed` at once; so is one of an unknown `kind` or
  with an `id` that is not 1 to 64 letters, digits and hyphens.
- **One that is left out** of `backups` is no longer reported, and its attempt is ended.
  A complete one is kept.
- **Bounds.** A call for one object, a listing or a check has 20 seconds, one for a segment
  of the log 60, and `backup-push` until `give_up_at`. A call ends with every process it
  started, also when the engine or the agent stops, so no two attempts run at once. Storage
  that hangs, refuses or is away holds up neither the database, the reports nor a stop.

The reports' `backups` hold each id's `state` (`waiting`, `running`, `complete` or
`failed`), its times, `size_bytes` and, as a code, the `reason`. A change of a state is
reported at once, at most every two seconds.

### Restore

A desired state's `restore` fills a new database from another database's location, the
*source*: `from` (as `backup_location`), the base `backup` to start from, which the service
chooses, `until`, a point in time, and `give_up_at`. Without `until` the database is as it
was when the backup ended. The agent only reads and lists the source.

- **Only a new database is restored:** on a volume without a data directory, of a database
  whose own `log/` is empty. A volume with a cluster is started as it is, whatever
  `restore` says.
- **The log comes from** the source's `log/`. An `on_demand` backup restored without
  `until` takes it from the backup's own prefix and needs nothing else.
- **The steps.** The agent checks `backup.json` (engine and major version, `until` not
  before `restorable_from`, room on the volume), fetches the backup into
  `<major>/restore/` beside the data directory, and recovers it there with an engine that
  listens on a local socket of its own, takes no network connection and archives nothing.
  It runs with the settings the source's control file records (`max_connections` and the
  like), without which the log cannot be replayed; the new database's parameters apply
  afterwards. Then the source's configuration is gone, the password of the administrator is
  removed (the source's never opens the new database; the service's is set once the engine
  runs), the engine is stopped, and `<major>/restore/data` is *renamed* to the data
  directory. Other roles keep the passwords they had in the source.
- **A stop or kill at any point is made good by the next start.** Before the rename there is
  no data directory. A completely fetched backup is kept for the same `id`, `backup` and
  `until`, and so is a recovery the engine can go on with; anything else is fetched again.
- **A point in time that cannot be reached** (before the backup ended, after the end of the
  log, or behind a gap) is `target_unreachable`, never another point. The engine can stop
  at a time only when a later transaction is in the log, which the source commits every
  minute.
- **A storage outage is not the end of the log.** Only a file WAL-G says is not there ends
  it (exit status 74). Any other failure is tried again until `give_up_at`.

The report's `restore` has the `id`, the `state` (`fetching`, `recovering`, `complete` or
`failed`), `progress_at` and, as a code, the `reason`. Until the engine runs, the report's
`state` is `starting` and its `health` `unavailable`. `complete` is reported once the
engine takes writes, and after every start for as long as the desired state has this
`restore`. When the data directory was made by another restore, or by none, `restore` is
left out and the database is `degraded`. A `failed` restore leaves the database `stopped`:
no engine is started and no empty database made in its place. It stays `failed` for its
`id`, also after a restart of the agent.

A restore keeps the source's prepared transactions. If the new database's
`max_prepared_transactions` is less than their number, the engine does not start until the
parameter is raised.

### Restore test

A desired state's `restore_test` restores a backup only to check it and reports a verdict,
in an instance made for it alone. It has the fields of a `restore` and its own `id`. The
instance never has a database: nothing else in the answer is used, so no password is set,
no certificate asked for, nothing archived and nothing written to the source's location.
The engine listens on a local socket alone, from its first start to its last, and nothing
that came with the data runs: no event trigger, subscription, autovacuum or preloaded
library, and no setting stored for a role or a database.

**The steps.** Only on an empty volume, on which the agent first notes whose test it is.
It fetches the backup and replays the log as a [restore](#restore) does, and in between
looks for every file the backup's own list names. Then it replaces the source's
configuration, stops the engine cleanly and checks the data by itself, never against the
source:

| Expected | Else |
| --- | --- |
| The engine starts on the restored data | `engine_unavailable` |
| It is the source's cluster (`cluster` of `backup.json`) | `wrong_data` |
| Its newest mark is no older than `mark` of `backup.json`, and at most a minute newer than `until` (without it, the backup's `restorable_from`) | `wrong_data` |
| Every database has its directory, every table and index its files | `files_missing` |
| Every page's checksum is right where the cluster has checksums, and every table is read to its end | `data_damaged` |
| A row written to the agent's own database is there after another restart | `write_failed` |

A backup whose `backup.json` has no `cluster` or `mark` is tested without what needs it.
Views, partitioned and foreign tables, temporary tables and a database left invalid by an
interrupted `DROP DATABASE` are not expected to have files. What a test cannot show: that
the source had stored what was meant, and damage that keeps a page's checksum right.

**The report** of such an instance has `state`, `health` and `restore_test`, and nothing
else: the `id`, the `state` (`fetching`, `recovering`, `checking`, then `passed` or
`failed`), `started_at`, `progress_at`, `recovered_at`, `completed_at`, `data_until` (the
newest mark), `data_bytes` and, as a code, the `reason`. `state` is `starting` until the
verdict and `stopped` after it, never `running`. No name or value of the data is in a
report or in the agent's log. The engine's and WAL-G's output can quote the data, so in a
test neither is passed on to the container's output, and the agent does not keep it.

`files_missing`, `wrong_data`, `data_damaged` and the reasons that no repeat of a restore
helps with fail a test at once; any other is tried again until `give_up_at`, and an
unreachable service does not end a test.

- **A stop or kill at any point is made good by the next start.** Up to the end of the
  recovery as a restore; after it, the source's configuration is replaced again and the
  checks begin again, with what an earlier write check left removed first. No process of
  an earlier attempt is left when one starts. What an attempt only repeats is not
  `progress_at`.
- **The verdict is final.** It is written to the volume before it is reported. From then
  on no engine is started, and it is reported with the same times for as long as the
  desired state has its `id`.
- **An instance tests once.** Another `id`, or a volume that was not empty, is `failed`
  with `volume_in_use`, which is not written down: the volume is left as it is. A running
  test or database is stopped for it.
- **A desired state without `restore_test` withdraws the test:** the engine stops and the
  instance reports `stopped`.
- **A volume that a test used never gets a database,** whatever the desired state says
  later.

## What the agent can reach

- **Files:** the volume at `/var/lib/postgresql` (the only place it writes data), the
  socket directory `/run/postgresql`, its configuration file, and the engine's programs.
  It changes the ownership of those two directories, never of what the volume holds.
  The certificate and its key are in `tls/` on the volume.
- **Privileges:** it starts as root, because the mount point of a new volume belongs to
  root, creates the two directories, and then becomes the `postgres` user (uid 999) for
  good: the engine and everything the agent does afterwards are unprivileged.
- **Network:** the engine listens on port 5432 of the host network; the agent talks to it
  over the local socket, and makes a TLS handshake with it over `127.0.0.1` to see which
  certificate it serves. Outgoing: the database service and the metadata service,
  when configured, and WAL-G's connections to the backup location, to the source's during a
  restore or a restore test, and, for its credentials, to the metadata service.
- **The node's counters:** `/proc/stat`, `/proc/diskstats` and the data volume's
  `statvfs`, for the measurements.
- **Processes:** the engine and its tools (`initdb`, `psql`, `pg_isready`, `pg_ctl`,
  `postgres -C`; `pg_controldata` during a restore; `pg_checksums` in a restore test), and
  `wal-g`. As process 1 of a test's instance it kills every other process of the container
  before each attempt.

## Running it

`origin-database-agent <command>`; the image's command is `run`.

| Command | |
| --- | --- |
| `run` | Runs the engine as process 1. `SIGHUP` reads the configuration again. |
| `status` | Prints the state, version, role, log position, whether it is in sync, and the parameters that wait for a restart, as JSON. |
| `apply-parameters <file>` | Makes the JSON object in the file (`-` for stdin) the customer's parameters. Prints what was reloaded and what needs a restart. |
| `set-admin-hash` | Reads a verifier from stdin and sets it. |
| `archive-segment <file>` | The engine's `archive_command`: archives the file to the backup location, and does nothing without one. |
| `restore-segment <file> <to>` | The `restore_command` of a [restore](#restore): fetches a file of the source's log. Exit status 1 says that the source has no such file. |

With a database service configured, `apply-parameters` holds only until the next desired
state is read.

The configuration file is `/etc/origin/database-agent.json` (`ORIGIN_DB_AGENT_CONFIG`).
Every field is optional:

```json
{
  "instance": { "memory_mib": 4096, "vcpus": 2 },
  "admin": { "user": "admin", "password_hash": "SCRAM-SHA-256$4096:..." },
  "parameters": { "max_connections": 200, "work_mem": "8MB" },
  "backup": {
    "location": "s3://bucket/prefix",
    "environment": { "AWS_REGION": "...", "AWS_ACCESS_KEY_ID": "...", "AWS_SECRET_ACCESS_KEY": "..." }
  },
  "service": { "endpoint": "https://..." }
}
```

`instance` overrides what the agent detects (the cgroup's memory limit, the CPUs it may
use). `backup.location` is an `s3://` URL or the absolute path of a directory;
`environment` holds WAL-G's other settings. The agent only checks at the start that this
location takes an upload: the log and the base backups go to the database service's
`backup_location` alone. `parameters` is the customer's *whole* set, of names on
the allowlist. `apply-parameters` changes them until the next `run`, which takes the
file's again.

The image sets `ORIGIN_DB_ENGINE=postgresql` and `ORIGIN_DB_ENGINE_MAJOR`: the image
selects the engine. Paths, the user and the grace period have defaults
(`src/settings.rs`).

## The images

`ghcr.io/origincloudhq/database-agent/postgresql-18` and `postgresql-19`:

- Debian 13, PostgreSQL from PostgreSQL's own repository, the agent, and WAL-G.
- **An extension allowlist** (`images/extensions.allowlist`): PostgreSQL's contrib
  modules that need no superuser, `pg_stat_statements`, pgvector and PostGIS. The build
  removes the files of every other extension; the image tests fail unless the engine
  lists exactly the names on the list. See [Extensions](#extensions).
- **[supautils](https://github.com/supabase/supautils) 4.0.1** (Apache-2.0), built from
  its source at a pinned checksum, [changed](images/supautils) and
  installed as the package `postgresql-<major>-supautils`, which the SBOM lists.
- **Three layers**: Debian's, the packages' with supautils, the agent's with WAL-G. The container OS
  needs container-supervisor 0.2.1 or later for more.
- **Reproducible.** Every input is pinned (`images/versions.env`): the base image by
  digest, the Debian packages by a snapshot of the archive, every package from
  PostgreSQL's repository by its version (`images/pgdg-<major>.lock`; the build fails on
  any other) and taken from its archive, which keeps old versions, WAL-G and the signing
  key by checksum, supautils' source by checksum, the agent by `Cargo.lock` and the
  compiler of `rust-toolchain.toml`. Timestamps are those of the commit. CI builds each
  image twice and fails unless the digests are the same.
- **An SBOM and provenance** are attached to every published image.
- **Published by digest.** Tagging `v<version>` runs the *Publish the images* workflow.
  The digests are in the run's summary and in the release's notes; the service
  references the images by them, never by tag.

## Extensions

The *admin* creates the extensions of `images/extensions.allowlist` in a database it
owns, with PostgreSQL's own statements:

```sql
CREATE EXTENSION vector;
CREATE EXTENSION postgis;
ALTER EXTENSION postgis UPDATE;
DROP EXTENSION vector;
```

`vector` and `postgis` need a superuser, which the admin is not.
[supautils](https://github.com/supabase/supautils), loaded by the agent with
`shared_preload_libraries`, is what runs these statements as the superuser. The images
replace its own handling of them with `images/supautils/origin_extensions.c`, which has
these rules.

**Who.** The admin, the one member of the role `origin_extensions`, which the agent
makes; only in a database it owns, and only for the extensions on the list, without
`pg_stat_statements` and `plpgsql`. Anywhere
else, `postgres` and `template1` among them, PostgreSQL decides as for any other role:
it lets a role that may create in the database create the *trusted* extensions, and
refuses the rest. The extensions and their objects belong to the superuser `postgres`.
The admin uses them, and cannot alter them.

**Where.** Every extension is installed in the schema `extensions` (`plpgsql` in
`pg_catalog`), and `search_path` is `"$user", public, extensions`, so their objects are
found without the schema's name. A database or role with a `search_path` of its own has
to keep `extensions` on it.

**Why there.** PostgreSQL runs an extension's install and update scripts with the
extension's schema, those of the extensions it requires, and the session's temporary
schema on the `search_path`. For an object someone else put there, a script running as
the superuser would be a way to run their code. So, for every role that is not a
superuser, and for trusted extensions too, whose scripts PostgreSQL itself runs as the
superuser:

- the schema is the superuser's, and no one else can create in it. A `SCHEMA` clause
  naming another one is refused, and so is moving an extension anywhere else;
- a database that lacks the schema gets it with the first extension the admin creates or
  moves there; another role's statement does not make it. If one of that name
  is there already and is not the superuser's alone, such as one the admin made, the
  statement is refused;
- `CREATE EXTENSION`, `ALTER EXTENSION ... UPDATE` and `... SET SCHEMA` are refused
  while `extensions`, or the schema of a required extension, holds an object that is not
  a superuser's, however it got there, and while a required extension has a member that
  is not a superuser's;
- an extension with a member that is not a superuser's is neither updated nor moved, and
  the admin cannot drop it;
- `CREATE EXTENSION` and `ALTER EXTENSION ... UPDATE` are refused while the session has
  temporary tables or types (`DISCARD TEMP` drops them);
- an extension whose control file fixes a schema of its own cannot be created. That is
  why `postgis_topology` (schema `topology`, which the admin could have made before) is
  not on the list;
- `CREATE EXTENSION ... CASCADE` is refused for the admin: it would create, as the
  superuser, extensions the statement does not name. Create the required ones first;
- `DROP EXTENSION ... CASCADE` is refused for the admin: it would drop, as the
  superuser, what depends on the extension, whoever owns it. Drop the dependents first;
- `pg_stat_statements`, which the agent manages itself, is the superuser's in every
  database, the admin's own included: the admin can neither drop nor change it.

**What is locked.** The admin's statements are checked against the catalog as it is at
that moment, in a `REPEATABLE READ` transaction too, and against what transactions still
open have written to it: such a statement is refused if it would be refused should one of
them commit, or roll back. What was checked then stays locked until the statement's
transaction ends:

- for `ALTER EXTENSION ... UPDATE`, `... SET SCHEMA` and `DROP EXTENSION`, the
  extension, and for `CREATE EXTENSION`, `... UPDATE` and `... SET SCHEMA`, the
  installed extensions it requires: `ALTER EXTENSION ... ADD` and `... DROP` on them
  wait;
- for `CREATE EXTENSION`, `ALTER EXTENSION ... UPDATE` and `... SET SCHEMA`, the
  system catalogs of schemas and of the objects in them: other sessions can read and
  write data, and wait to create, alter or drop an object in this database, temporary
  tables included. Autovacuum of those catalogs waits too.

**Run these statements in short transactions**, each on its own where you can: an
elevated extension statement holds its locks on the catalogs until its transaction ends,
and while it does, others cannot create tables, temporary ones among them, or indexes,
or change privileges, and `VACUUM` and `ANALYZE` wait. The statement itself waits at
most 3 seconds for each lock it needs for its checks (less with a smaller
`lock_timeout`), so that it does not queue behind a long transaction and hold others up;
then it fails with `could not lock what the extension statement is checked against`, and
can be run again.

**Restoring a dump.** The admin leaves the schema `extensions` and the agent's own
`pg_stat_statements`, which new databases have from `template1`, out of it:

```bash
pg_dump --exclude-schema=extensions --exclude-extension=pg_stat_statements appdb
```

The dump still has the `CREATE EXTENSION` statements, and a database without the schema
gets it with the first one, so it restores into a database made from `template0` or
`template1`. A dump with the schema in it does not restore into one from `template0`:
the admin would make `extensions` and own it, and the extensions are then refused.

**Databases of version 0.2.0 and before** have extensions in `public`. The agent moves
`pg_stat_statements` in `postgres` and `template1` at its start. Elsewhere, move an
extension before updating it: `ALTER EXTENSION <name> SET SCHEMA extensions`. What
names its objects with `public.` has to follow. This does not apply to
`pg_stat_statements` in the admin's databases: the admin can neither move nor update it.

An extension can be moved if all of the following hold:

- its members are all a superuser's, as PostgreSQL makes them when any role creates a
  trusted extension;
- PostgreSQL can relocate it (`relocatable` in `pg_available_extension_versions`);
- the extensions it requires are in `extensions` already, so move those first.

The admin's own objects in an extension it owns (added with `ALTER EXTENSION ... ADD`)
are taken out with `ALTER EXTENSION <name> DROP ...`, after which it can be moved. An
extension that still cannot be moved is replaced: dump the data that depends on it, drop
those dependents and the extension, create it again (it lands in `extensions`) and
restore. The admin cannot drop an extension with a member that is not a superuser's; take
the member out first.

Upstream, the library also lets its privileged role alter other roles and create event
triggers, publications and foreign data wrappers. The images patch this out.

## Building and verifying

You need Rust (the version `rust-toolchain.toml` pins; `rustup` installs it), Docker
with buildx, and for the tests nothing else.

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test   # no engine needed

release/build.sh dist                  # the agent: static, reproducible
release/build-image.sh 18 load         # origin-database-agent-postgresql:18 in your Docker
release/check-reproducible.sh          # the binary, built twice from two paths
release/check-image-reproducible.sh 18 # the image, built twice

# The tests against the real engine, in containers of the image:
ORIGIN_DB_TEST_IMAGE=origin-database-agent-postgresql:18 \
  cargo test --test engine --test image -- --ignored --test-threads=2
```

The engine tests cover TLS (none without it, no CBC suite, the certificate, its renewal and
one the engine cannot load), the service's password, a kill at every step of the first initialization (and in the
middle of `initdb` and of the start), a stop with an open idle connection (well within
30 seconds, with no recovery at the next start), parameters (reload, restart, refusal),
the admin's rights, and that no log line holds the password hash. Archiving, base backups
restore and restore tests (also a kill at each of their steps) run against a test S3
server that refuses deletes (`tests/fixtures/s3.py`).
`ORIGIN_DB_AGENT_PAUSE_AT=<step>` is their hook: the agent waits at that step until it is
killed, or until a test lets it go on. No image sets it. To try a changed agent without building the image again,
set `ORIGIN_DB_TEST_AGENT_BIN` to the musl binary and `ORIGIN_DB_TEST_MAJOR` to the
image's major: the binary is mounted into the container (an official `postgres` image
does not do, it lacks supautils). `ORIGIN_DB_TEST_VOLUME_DIR` puts the volumes in a
directory of the host (a tmpfs one is fast).

**To verify a published image:** build the same commit with `release/build-image.sh <major> oci out.tar`
and compare the image digest in `out.tar`'s `index.json` with the digest of the manifest
for `linux/amd64` in the published image's index (`docker buildx imagetools inspect
<image>@<digest> --raw`). The index also lists the SBOM and the provenance, which carry
the time they were made, so only the image's own manifest is the same. Read the SBOM with
`docker buildx imagetools inspect <image>@<digest> --format '{{ json .SBOM }}'`.

## License

Apache-2.0, see [LICENSE](LICENSE).
