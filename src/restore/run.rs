//! The steps of a restore, up to the data directory: check, fetch, and the
//! engine's recovery. Every step can be repeated: what was fetched completely is
//! kept for the same `id`, `backup` and `until`, anything else is removed.

use super::segment::{self, Source};
use super::{DesiredRestore, Restore, RestoreState, SourceBackup};
use crate::backup::{Kind, Reason, Record, is_an_id};
use crate::config::Config;
use crate::engine::{Call, Deadline, Engine, RestoreTarget};
use crate::error::{Error, Result};
use crate::files;
use crate::log;
use crate::postgres::{PostgresEngine, RestoreDir};
use crate::settings::Settings;
use crate::time;
use crate::walg::{Failure, Store};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// How often the desired state and the progress are looked at.
const LOOK: Duration = Duration::from_millis(200);
/// How often the fetched files are added up: the walk costs something.
const MEASURE: Duration = Duration::from_secs(2);
/// A `give_up_at` further away than this is as good as this.
const FAR: Duration = Duration::from_secs(365 * 86_400);

/// What `state.json` says of the files beside it: they are a complete fetch of
/// this.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Fetched {
    id: String,
    backup: SourceBackup,
    until: Option<String>,
}

impl Fetched {
    fn of(want: &DesiredRestore) -> Self {
        Fetched {
            id: want.id.clone(),
            backup: want.backup.clone(),
            until: want.until.clone(),
        }
    }
}

/// How far an attempt has come. A later step is further than all of an earlier
/// one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reached {
    /// The bytes of the base backup.
    Fetched(u64),
    /// The segment of the log fetched last; empty for another file of it, which
    /// says nothing of how far that is.
    Replayed(String),
    /// What of the restored data a test has checked.
    Checked(usize),
}

impl Reached {
    fn in_the_log(file: &str) -> Self {
        let segment = file.len() == 24 && file.bytes().all(|b| b.is_ascii_hexdigit());
        Reached::Replayed(if segment { file } else { "" }.to_owned())
    }
}

/// What a fetch and a recovery are done for: a restore, or a test of one.
pub trait Asked {
    /// What the desired state asks for now.
    fn desired(&self) -> Option<DesiredRestore>;
    /// It got on: more of the base backup, or another segment of the log.
    fn progressed(&self, id: &str, reached: Reached);
    /// Why the last attempt failed, while it goes on.
    fn set_reason(&self, id: &str, reason: Reason);
}

pub struct Context<'a> {
    pub settings: &'a Settings,
    pub config: &'a Config,
    pub asked: &'a dyn Asked,
    pub stopping: &'a AtomicBool,
    /// Takes in the desired state, and does what else the agent does while it
    /// waits.
    pub poll: &'a mut dyn FnMut(),
}

impl Context<'_> {
    pub(crate) fn stops(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    pub(crate) fn wait(&mut self, limit: Duration) {
        let until = Instant::now() + limit;
        while Instant::now() < until && !self.stops() {
            (self.poll)();
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Makes the data directory from the restore the desired state asks for, however
/// long that takes. `false` when the agent is asked to stop, which is also how
/// the wait after a failure ends: no engine is started, and no empty database
/// is made in the restore's place.
pub fn run(mut context: Context, restore: &Restore, engine: &mut PostgresEngine) -> Result<bool> {
    // A cluster of another version is the database's data.
    engine.refuse_other_majors()?;
    let mut retry = RETRY_MIN;
    let mut last_id = None;
    loop {
        if context.stops() {
            return Ok(false);
        }
        (context.poll)();
        let Some(want) = restore.desired().filter(|w| !restore.has_failed(&w.id)) else {
            context.wait(Duration::from_secs(1));
            continue;
        };
        if last_id.as_ref() != Some(&want.id) {
            retry = RETRY_MIN;
            last_id = Some(want.id.clone());
        }
        let before = restore.reason(&want.id);
        let attempted = attempt(&mut context, restore, engine, &want);
        if context.stops() {
            return Ok(false);
        }
        let Err(mut failure) = attempted else {
            restore.made(&want.id);
            log::info(&format!("the restore {} has made the database", want.id));
            return Ok(true);
        };
        // What is asked for now is something else: nothing is said of this one.
        let Some(now) = restore.desired().filter(|now| now.is_same(&want)) else {
            continue;
        };
        if now.is_over() {
            failure.reason = at_the_end(failure.reason, restore.reason(&want.id).or(before));
        }
        log::info(&format!("the restore {} failed: {failure}", want.id));
        if is_final(failure.reason) || now.is_over() {
            restore.fail(&want.id, failure.reason);
        } else {
            restore.set_reason(&want.id, failure.reason);
            context.wait(retry);
            retry = (retry * 2).min(RETRY_MAX);
        }
    }
}

/// The reason of an attempt that ends at `give_up_at`, when `before` it
/// another was said: a call ended at that time says nothing of what failed.
pub(crate) fn at_the_end(reason: Reason, before: Option<Reason>) -> Reason {
    if matches!(reason, Reason::StorageUnreachable | Reason::TimedOut) {
        before.unwrap_or(Reason::TimedOut)
    } else {
        reason
    }
}

/// No repeat can help.
pub(crate) fn is_final(reason: Reason) -> bool {
    matches!(
        reason,
        Reason::DataMissing
            | Reason::BackupMissing
            | Reason::WrongEngine
            | Reason::TargetUnreachable
            | Reason::VolumeTooSmall
            | Reason::Unsupported
    )
}

pub(crate) fn internal(e: impl std::fmt::Display) -> Failure {
    Failure::new(Reason::Internal, e.to_string())
}

fn unsupported(what: &str) -> Failure {
    Failure::new(Reason::Unsupported, what)
}

/// One try, from wherever an earlier one got to, to the data directory.
fn attempt(
    context: &mut Context,
    restore: &Restore,
    engine: &mut PostgresEngine,
    want: &DesiredRestore,
) -> std::result::Result<(), Failure> {
    let dir = engine.restore_dir();
    fetch_unless_kept(context, &dir, want, || {
        restore.enter(&want.id, RestoreState::Fetching);
    })?;
    let admin = restore.admin();
    replaying(
        context,
        &dir,
        want,
        || restore.enter(&want.id, RestoreState::Recovering),
        |deadline| {
            engine.restore(
                &RestoreTarget {
                    id: want.id.clone(),
                    until: want.until.clone(),
                    admin,
                },
                deadline,
            )
        },
    )
}

/// The kind and the point in time of what is asked for, when the agent knows
/// them.
pub(crate) fn understood(
    want: &DesiredRestore,
) -> std::result::Result<(Kind, Option<SystemTime>), Failure> {
    let kind = Kind::of(&want.backup.kind).ok_or_else(|| unsupported("the kind is unknown"))?;
    if !is_an_id(&want.backup.id) {
        return Err(unsupported("the backup's id is none"));
    }
    let until = match &want.until {
        Some(text) => Some(time::parse_utc(text).ok_or_else(|| unsupported("until is no time"))?),
        None => None,
    };
    if !want.from.is_usable() {
        return Err(internal("the source's location cannot be used"));
    }
    Ok((kind, until))
}

/// Steps 2 and 3 of a restore: the check and the fetch, unless what is there is
/// a complete fetch of this. `entered` says that it begins.
pub(crate) fn fetch_unless_kept(
    context: &mut Context,
    dir: &RestoreDir,
    want: &DesiredRestore,
    entered: impl FnOnce(),
) -> std::result::Result<(), Failure> {
    let (kind, until) = understood(want)?;
    let kept = read_fetched(dir).is_some_and(|fetched| fetched == Fetched::of(want))
        && dir.data().join("PG_VERSION").exists();
    if !kept {
        entered();
        fetch(context, dir, want, kind, until)?;
    }
    Ok(())
}

/// Step 4 of a restore: `replay` in an engine whose log comes from the source,
/// within the time there is. `entered` says that it begins.
pub(crate) fn replaying(
    context: &mut Context,
    dir: &RestoreDir,
    want: &DesiredRestore,
    entered: impl FnOnce(),
    replay: impl FnOnce(&mut Deadline) -> std::result::Result<(), Failure>,
) -> std::result::Result<(), Failure> {
    let (kind, until) = understood(want)?;
    // An on-demand backup is restored to its end from its own prefix alone.
    let prefix = match (kind, until) {
        (Kind::OnDemand, None) => kind.prefix(&want.backup.id),
        _ => "log".to_owned(),
    };
    let mut source = Source {
        location: want.from.clone(),
        prefix,
    };
    source.store(dir).map_err(internal)?;
    entered();

    let mut watch = Watch::new(context, want);
    let mut seen = segment::fetched(dir);
    let asked = context.asked;
    let mut deadline = |_: Call| {
        watch.until(context, |now| {
            if now.from != source.location {
                source.location = now.from.clone();
                if let Err(e) = source.store(dir) {
                    log::info(&format!("the source's location cannot be kept: {e}"));
                }
            }
            let fetched = segment::fetched(dir);
            if fetched != seen {
                seen = fetched;
                if let Some(file) = &seen {
                    asked.progressed(&now.id, Reached::in_the_log(file));
                }
            }
            if let Some(reason) = segment::last_reason(dir) {
                asked.set_reason(&now.id, reason);
            }
        })
    };
    replay(&mut deadline)
}

/// Until when the attempt may go on, asked while it runs.
pub(crate) struct Watch {
    want: DesiredRestore,
    looked: Instant,
    until: Instant,
}

impl Watch {
    pub(crate) fn new(context: &Context, want: &DesiredRestore) -> Self {
        let now = Instant::now();
        let mut watch = Watch {
            want: want.clone(),
            looked: now,
            until: now,
        };
        watch.until = watch.end(context, want);
        watch
    }

    fn end(&self, context: &Context, now: &DesiredRestore) -> Instant {
        let instant = Instant::now();
        if context.stops() || !now.is_same(&self.want) {
            return instant;
        }
        let left = time::parse_utc(&now.give_up_at)
            .and_then(|at| at.duration_since(SystemTime::now()).ok())
            .unwrap_or_default();
        instant + left.min(FAR)
    }

    /// `look` is called with the desired restore now and then.
    pub(crate) fn until(
        &mut self,
        context: &mut Context,
        mut look: impl FnMut(&DesiredRestore),
    ) -> Instant {
        if context.stops() {
            return Instant::now();
        }
        if self.looked.elapsed() >= LOOK {
            self.looked = Instant::now();
            (context.poll)();
            match context.asked.desired() {
                Some(now) => {
                    self.until = self.end(context, &now);
                    if now.is_same(&self.want) {
                        look(&now);
                    }
                }
                None => self.until = Instant::now(),
            }
        }
        self.until
    }
}

fn read_fetched(dir: &RestoreDir) -> Option<Fetched> {
    serde_json::from_slice(&fs::read(dir.state()).ok()?).ok()
}

/// Checks that the backup can be restored here, and fetches it.
fn fetch(
    context: &mut Context,
    dir: &RestoreDir,
    want: &DesiredRestore,
    kind: Kind,
    until: Option<SystemTime>,
) -> std::result::Result<(), Failure> {
    let settings = context.settings;
    log::step("restore-check");
    dir.clear().map_err(internal)?;
    let prefix = kind.prefix(&want.backup.id);
    let store = Store::new(settings, context.config, &want.from, prefix);
    let mut watch = Watch::new(context, want);
    let small = settings.walg_timeout;
    let record = store.read("backup.json", &mut || {
        watch.until(context, |_| {}).min(Instant::now() + small)
    })?;
    let missing = || Failure::new(Reason::BackupMissing, "the source has no such backup");
    let record: Record = serde_json::from_str(&record.ok_or_else(missing)?)
        .map_err(|_| internal("backup.json cannot be read"))?;
    if record.id != want.backup.id || record.kind != kind {
        return Err(missing());
    }
    if record.engine != settings.engine || record.engine_version != settings.major.to_string() {
        return Err(Failure::new(
            Reason::WrongEngine,
            "the backup is of another engine or version",
        ));
    }
    let restorable = time::parse_utc(&record.restorable_from)
        .ok_or_else(|| internal("backup.json has no time it is restorable from"))?;
    if until.is_some_and(|until| until < restorable) {
        return Err(Failure::new(
            Reason::TargetUnreachable,
            "until is before the backup ended",
        ));
    }
    let free = files::free_bytes(&settings.data_root).map_err(internal)?;
    if free < record.data_bytes {
        return Err(Failure::new(
            Reason::VolumeTooSmall,
            "the data does not fit on the volume",
        ));
    }
    if !record
        .name
        .strip_prefix("base_")
        .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        return Err(internal("backup.json names no backup"));
    }

    log::step("restore-fetch");
    let data = dir.data();
    dir.create().map_err(internal)?;
    let mut measured = Instant::now();
    let mut size = 0;
    let asked = context.asked;
    store.backup_fetch(&data, &record.name, &mut || {
        let until = watch.until(context, |_| {});
        if measured.elapsed() >= MEASURE {
            measured = Instant::now();
            let now = size_of(&data);
            if now > size {
                size = now;
                asked.progressed(&want.id, Reached::Fetched(size));
            }
        }
        until
    })?;
    asked.progressed(&want.id, Reached::Fetched(size_of(&data)));
    dir.take_over(settings.major).map_err(|e| match e {
        Error::Invalid(what) => Failure::new(Reason::WrongEngine, what),
        e => internal(e),
    })?;
    files::sync_filesystem(&data).map_err(internal)?;
    let text = serde_json::to_string(&record).expect("plain data");
    files::write_atomic(&dir.record(), &text).map_err(internal)?;
    let text = serde_json::to_string(&Fetched::of(want)).expect("plain data");
    files::write_atomic(&dir.state(), &text).map_err(internal)?;
    log::step("restore-fetched");
    Ok(())
}

/// What the files under `dir` hold; what cannot be seen counts as nothing.
pub(crate) fn size_of(dir: &Path) -> u64 {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != ErrorKind::NotFound {
                log::info(&format!("the fetched files cannot be seen: {e}"));
            }
            return 0;
        }
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some(if meta.is_dir() {
                size_of(&entry.path())
            } else {
                meta.len()
            })
        })
        .sum()
}
