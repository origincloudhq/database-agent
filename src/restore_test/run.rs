//! The steps of a restore test: the volume, the fetch and the recovery as a
//! restore's, the checks, and the verdict, which is written down before it is
//! reported.

use super::{NOTE, Note, RestoreTest, TestReport, TestState, VERDICT, now};
use crate::backup::{Reason, Record};
use crate::engine::{Call, Engine, Expected};
use crate::error::Result;
use crate::log;
use crate::postgres::{PostgresEngine, RESTORE_MARKER, RestoreDir};
use crate::restore::{
    Asked, Context, DesiredRestore, Watch, at_the_end, fetch_unless_kept, internal, is_final,
    replaying, size_of, understood,
};
use crate::time;
use crate::walg::{Failure, Store};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::time::{Duration, Instant};

const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// How much newer than what was asked for the newest mark may be: one is left
/// every minute.
const MARK_AHEAD: Duration = Duration::from_secs(60);

/// Tests what the desired state asks for, and waits once it has: returns when
/// the agent is asked to stop. No engine then runs.
pub fn run(mut context: Context, test: &RestoreTest, engine: &mut PostgresEngine) -> Result<()> {
    let mut retry = RETRY_MIN;
    let mut last_id = None;
    // How much of the data any attempt has checked: a repeat is no progress.
    let mut furthest = 0;
    while !context.stops() {
        (context.poll)();
        let Some(want) = test.desired() else {
            context.wait(Duration::from_secs(1));
            continue;
        };
        if let Some(verdict) = test.verdict().filter(|v| v.id == want.id) {
            test.set(verdict);
            context.wait(Duration::from_secs(1));
            continue;
        }
        let note = match test.claim(&want.id) {
            Ok(Some(note)) => note,
            Ok(None) => {
                // Back to the volume's own id, its report is set up again.
                last_id = None;
                in_use(test, &want.id);
                context.wait(Duration::from_secs(1));
                continue;
            }
            Err(e) => {
                log::info(&format!("the volume cannot be looked at: {e}"));
                context.wait(Duration::from_secs(1));
                continue;
            }
        };
        if last_id.as_ref() != Some(&want.id) {
            retry = RETRY_MIN;
            furthest = 0;
            last_id = Some(want.id.clone());
            let mut report = TestReport::new(&want.id);
            report.started_at = Some(note.started_at.clone());
            report.recovered_at = note.recovered_at.clone();
            test.set(report);
        }
        let before = test.report().and_then(|report| report.reason);
        let attempted = attempt(&mut context, test, engine, &want, note, &mut furthest);
        if context.stops() {
            break;
        }
        // What is asked for now is something else: nothing is said of this one.
        let Some(now) = test.desired().filter(|now| now.is_same(&want)) else {
            continue;
        };
        let reason = match attempted {
            Ok(()) => None,
            Err(mut failure) => {
                if now.is_over() {
                    let said = test.report().and_then(|report| report.reason);
                    failure.reason = at_the_end(failure.reason, said.or(before));
                }
                log::info(&format!("the restore test {} failed: {failure}", want.id));
                if !is_test_final(failure.reason) && !now.is_over() {
                    test.set_reason(&want.id, failure.reason);
                    context.wait(retry);
                    retry = (retry * 2).min(RETRY_MAX);
                    continue;
                }
                Some(failure.reason)
            }
        };
        if !write_verdict(test, &want.id, reason) {
            context.wait(retry);
            retry = (retry * 2).min(RETRY_MAX);
        }
    }
    Ok(())
}

/// The volume is another's: `id` has failed, which is never written down.
fn in_use(test: &RestoreTest, id: &str) {
    let found = test
        .report()
        .is_some_and(|r| r.reason == Some(Reason::VolumeInUse));
    if found {
        return;
    }
    log::info(&format!(
        "the restore test {id} failed: the volume is not empty, or is another test's"
    ));
    let mut report = TestReport::new(id);
    report.state = TestState::Failed;
    report.reason = Some(Reason::VolumeInUse);
    report.started_at = Some(now());
    report.completed_at = report.started_at.clone();
    test.set(report);
}

/// Step 5. `false` when the verdict cannot be kept, so it is not reported.
fn write_verdict(test: &RestoreTest, id: &str, reason: Option<Reason>) -> bool {
    let Some(mut verdict) = test.report().filter(|report| report.id == id) else {
        return false;
    };
    verdict.state = match reason {
        Some(_) => TestState::Failed,
        None => TestState::Passed,
    };
    verdict.reason = reason;
    verdict.completed_at = Some(now());
    if let Err(e) = test.write(VERDICT, &verdict) {
        log::info(&format!(
            "the verdict of the restore test cannot be kept: {e}"
        ));
        return false;
    }
    if reason.is_none() {
        log::info(&format!("the restore test {id} has passed"));
    }
    test.set(verdict);
    true
}

/// No repeat can help.
fn is_test_final(reason: Reason) -> bool {
    is_final(reason)
        || matches!(
            reason,
            Reason::FilesMissing | Reason::WrongData | Reason::DataDamaged
        )
}

/// One try, from wherever an earlier one got to, through the checks.
fn attempt(
    context: &mut Context,
    test: &RestoreTest,
    engine: &mut PostgresEngine,
    want: &DesiredRestore,
    mut note: Note,
    furthest: &mut usize,
) -> std::result::Result<(), Failure> {
    let (_, until) = understood(want)?;
    let dir = engine.restore_dir();
    // Once recovery has ended, neither the source's log nor the backup is read.
    if !dir.recovered().exists() {
        fetch_unless_kept(context, &dir, want, || {
            test.change(&want.id, |r| r.state = TestState::Fetching);
        })?;
        // Before the recovery: the log may rightly remove a file later.
        if !dir.recovering().exists() {
            check_files(context, &dir, want)?;
        }
        replaying(
            context,
            &dir,
            want,
            || test.change(&want.id, |r| r.state = TestState::Recovering),
            |deadline| engine.recover_for_test(want.until.as_deref(), deadline),
        )?;
    }
    let recovered_at = note.recovered_at.get_or_insert_with(now).clone();
    test.write(NOTE, &note).map_err(internal)?;

    let record = read_record(&dir)?;
    let time = |text: &str| time::parse_utc(text).ok_or_else(|| internal("a time of backup.json"));
    let expected = Expected {
        cluster: record.cluster,
        mark_from: record.mark.as_deref().map(time).transpose()?,
        mark_to: match until {
            Some(until) => until,
            None => time(&record.restorable_from)?,
        } + MARK_AHEAD,
    };
    let data_bytes = size_of(&dir.data());
    test.change(&want.id, |r| {
        r.state = TestState::Checking;
        r.recovered_at = Some(recovered_at);
        r.data_bytes = Some(data_bytes);
    });

    let mut watch = Watch::new(context, want);
    let mut deadline = |_: Call| watch.until(context, |_| {});
    let mut checked = 0;
    let mut data_until = None;
    let verdict = engine.check_restored(&expected, &mut data_until, &mut deadline, &mut || {
        checked += 1;
        if checked > *furthest {
            *furthest = checked;
            test.progressed(&want.id);
        }
    });
    if data_until.is_some() {
        test.change(&want.id, |r| r.data_until = data_until);
    }
    verdict
}

fn read_record(dir: &RestoreDir) -> std::result::Result<Record, Failure> {
    let text = fs::read(dir.record()).map_err(internal)?;
    serde_json::from_slice(&text).map_err(|_| internal("the kept backup.json cannot be read"))
}

/// WAL-G's list of what a backup holds, of what is read of it.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct FileList {
    /// Each file and directory, by its path below the data directory.
    files: BTreeMap<String, Listed>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Listed {
    /// Not stored in this backup.
    #[serde(default)]
    is_skipped: bool,
}

/// Every file the backup's list says was stored is there.
fn check_files(
    context: &mut Context,
    dir: &RestoreDir,
    want: &DesiredRestore,
) -> std::result::Result<(), Failure> {
    let (kind, _) = understood(want)?;
    let record = read_record(dir)?;
    let settings = context.settings;
    let store = Store::new(
        settings,
        context.config,
        &want.from,
        kind.prefix(&want.backup.id),
    );
    let mut watch = Watch::new(context, want);
    let small = settings.walg_timeout;
    let object = format!("basebackups_005/{}/files_metadata.json", record.name);
    let list = store.read(&object, &mut || {
        watch.until(context, |_| {}).min(Instant::now() + small)
    })?;
    let missing = |what: &str| Failure::new(Reason::FilesMissing, what);
    let list = list.ok_or_else(|| missing("the backup has no list of its files"))?;
    // Without the parser's message, which quotes the list.
    let list: FileList = serde_json::from_str(&list)
        .map_err(|_| internal("the backup's list of files cannot be read"))?;
    let data = dir.data();
    let there = |path: &str| {
        let path = path.trim_start_matches('/');
        // The agent removes these itself, also before a recovery that was cut
        // short began.
        let top = path.split('/').next().unwrap_or(path);
        [
            RESTORE_MARKER,
            "conf.d",
            "pg_log",
            "standby.signal",
            "postmaster.pid",
        ]
        .contains(&top)
            || data.join(path).symlink_metadata().is_ok()
    };
    if list
        .files
        .iter()
        .any(|(path, listed)| !listed.is_skipped && !there(path))
    {
        return Err(missing("a file the backup's list names is not there"));
    }
    Ok(())
}
