//! The agent as the container's process 1: starts the engine, keeps it
//! running, and stops it on `SIGTERM`. With a database service configured, the
//! customer's parameters and the administrator's password are what that service
//! says, and the certificate the engine serves is one it signed. That service
//! also says where the log is archived to.

mod admin;
mod certificate;

use crate::backup::{self, Archive, ArchiveReport, BackupReport, Backups};
use crate::certificate::Certificate;
use crate::config::Config;
use crate::engine::{ApplyOutcome, Engine, Parameters, RunState};
use crate::error::{Error, Result};
use crate::instance::Instance;
use crate::log;
use crate::measure::{Measurements, Sampler};
use crate::postgres::PostgresEngine;
use crate::proc;
use crate::restore::{self, Asked, Restore, RestoreReport};
use crate::restore_test::{self, RestoreTest, TestReport};
use crate::scram::ScramVerifier;
use crate::service::{self, Client, DesiredState, Details, Handle, Source, Timings};
use crate::settings::Settings;
use crate::signals::Signals;
use crate::walg;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use admin::AdminPassword;
use certificate::ServedCertificate;

/// The longest wait between two tries to list the archive.
const LIST_RETRY_MAX: Duration = Duration::from_secs(30);

/// How long one request to the database service may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The engine for the image the agent is in.
pub fn select_engine(
    settings: &Settings,
    config: &Config,
    interrupt: Arc<AtomicBool>,
) -> Result<PostgresEngine> {
    match settings.engine.as_str() {
        "postgresql" => {
            let detected = Instance::detect();
            let instance = Instance {
                memory_mib: config.instance.memory_mib.unwrap_or(detected.memory_mib),
                vcpus: config.instance.vcpus.unwrap_or(detected.vcpus),
            };
            let user = config
                .admin
                .as_ref()
                .map(|a| a.user.clone())
                .unwrap_or_else(|| "admin".into());
            Ok(PostgresEngine::new(settings.clone(), instance)
                .with_admin_user(&user)
                .with_interrupt(interrupt))
        }
        other => Err(Error::Config(format!("this image has no engine {other:?}"))),
    }
}

/// What the desired state drives, besides the engine.
#[derive(Clone)]
struct Work {
    archive: Arc<Archive>,
    backups: Arc<Backups>,
    restore: Arc<Restore>,
    test: Arc<RestoreTest>,
}

/// Runs until the engine is stopped. Returns the exit code of the process.
pub fn run(settings: &Settings, signals: &Signals) -> Result<i32> {
    let config = Config::load(&settings.config_path)?;
    let admin = config.admin_hash()?;
    let mut engine = select_engine(settings, &config, signals.stop_flag())?;
    let archive = Archive::open(settings, engine.wal_dir())?;
    let backups = Backups::new(archive.clone());
    let restore = Restore::new(
        archive.clone(),
        &settings.data_root,
        engine.has_cluster(),
        engine.restored_by(),
    );
    let work = Work {
        archive,
        backups,
        restore,
        test: RestoreTest::new(&settings.data_root),
    };
    let mut service = Service::start(
        settings,
        &config,
        signals,
        engine.failed_logins(),
        work.clone(),
    )?;
    if service.is_some() && !config.parameters.is_empty() {
        log::info("the parameters come from the database service: the file's are not read");
    }

    let result = run_engine(
        settings,
        signals,
        &config,
        admin,
        &mut engine,
        &mut service,
        &work,
    );
    if let Some(service) = &service {
        // The stop may have taken 28 of the container's 30 seconds.
        service.handle.finish(Duration::from_secs(1));
    }
    result
}

fn run_engine(
    settings: &Settings,
    signals: &Signals,
    config: &Config,
    admin: Option<(String, ScramVerifier)>,
    engine: &mut PostgresEngine,
    service: &mut Option<Service>,
    work: &Work,
) -> Result<i32> {
    let (archive, test) = (&work.archive, work.test.as_ref());
    // A database's certificate is asked for as early as it can be; a restore
    // test asks for none, so a new volume waits to hear what it is for.
    if engine.has_cluster()
        && let Some(service) = service
    {
        service.start_certificate();
    }
    // A new cluster is made as the service desires it. An existing one starts
    // without it: an outage of the service does not keep a database down.
    if let Some(service) = service
        && !engine.has_cluster()
    {
        log::info("waiting for the desired state before the first start");
        while !service.has_desired() {
            if signals.stop_requested() {
                return Ok(0);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    // A volume a test has used never gets a database.
    if test.desired().is_some() || test.holds_the_volume() {
        return run_test(settings, signals, config, engine, test);
    }
    if let Some(service) = service {
        service.start_certificate();
    }

    if engine.has_cluster() {
        // What a restore left behind after it had made the cluster.
        engine.restore_dir().clear()?;
    } else {
        if !is_new_database(settings, signals, config, engine, service, archive)? {
            return Ok(0);
        }
        // Only the database service asks for a restore.
        if let Some(service) = service
            && !restore_new_database(settings, signals, config, engine, service)?
        {
            return Ok(0);
        }
    }

    let started = (|| -> Result<()> {
        engine.initialize()?;
        match service {
            Some(service) => {
                service.apply(engine);
                // A certificate that is there already is served from the start on.
                service.apply_certificate(engine);
            }
            None => match engine.apply_parameters(&config.parameter_texts()) {
                Ok(_) => {}
                // As at a reload: a refused change leaves the parameters as they were.
                Err(e @ Error::Invalid(_)) => log::info(&format!(
                    "the parameters are refused, the engine starts with the last accepted ones: {e}"
                )),
                Err(e) => return Err(e),
            },
        }
        // Before the engine accepts writes: a broken backup path shows at once.
        // It is reported and the engine starts: a database that is down helps no one.
        // Once the service has given a location, the file's is not read.
        if let Some(backup) = &config.backup
            && archive.location().is_none()
        {
            match walg::check(settings, backup) {
                Ok(()) => log::info("the backup location takes uploads"),
                Err(e) => log::info(&format!("the check of the backup location failed: {e}")),
            }
        }
        engine.start()?;
        // The service's password, once it has named one, is the only one.
        if let Some((_, hash)) = &admin
            && !service.as_ref().is_some_and(|s| s.admin.is_managed())
        {
            log::step("admin");
            engine.set_admin_hash(hash)?;
        }
        Ok(())
    })();
    match started {
        Ok(()) => {
            log::info("the engine runs");
            if let Some(service) = service {
                service.restore.started();
            }
            backup::close_segments(
                archive.clone(),
                select_engine(settings, config, Arc::default())?,
            );
            // What the agent does in the engine at its start is done: the run's
            // counting of the engine begins.
            // Here and not in the sampler, which may be busy at this moment.
            if let Some(service) = service {
                service.count_the_engine_from_now(&engine.failed_logins());
                // Only the service asks for base backups.
                backup::take_backups(
                    service.backups.clone(),
                    settings.clone(),
                    // Only the metadata service's address is wanted of it.
                    Config::load(&settings.config_path).unwrap_or_default(),
                    select_engine(settings, config, Arc::default())?,
                    signals.stop_flag(),
                );
            }
        }
        Err(Error::Interrupted) => return finish(engine),
        Err(e) => {
            // Stop what is running, so that the exit leaves a clean cluster.
            let _ = engine.stop();
            return Err(e);
        }
    }

    let mut last_admin = admin;
    loop {
        if signals.stop_requested() {
            return finish(engine);
        }
        if signals.take_reload() {
            let managed = service.as_ref().is_some_and(|s| s.admin.is_managed());
            match reload(settings, engine, service.is_none(), managed, &last_admin) {
                Ok(a) => last_admin = a,
                Err(e) => log::info(&format!(
                    "reading the configuration again failed, the engine keeps what it has: {e}"
                )),
            }
        }
        if test.desired().is_some() {
            engine.stop()?;
            return run_test(settings, signals, config, engine, test);
        }
        if let Some(service) = service {
            service.apply(engine);
            service.admin.apply(engine, &service.handle);
            service.apply_certificate(engine);
        }
        if !engine.is_child_alive()? {
            return Err(Error::Engine(
                "the engine exited without being asked to".into(),
            ));
        }
        reap_orphans();
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether an empty database may be made on a volume without a data directory:
/// only one that never ran. With a location, `log/` says so. Returns `false`
/// when the agent is asked to stop, which is also how the wait ends for a
/// database whose data is missing: it starts no engine.
fn is_new_database(
    settings: &Settings,
    signals: &Signals,
    config: &Config,
    engine: &PostgresEngine,
    service: &mut Option<Service>,
    archive: &Archive,
) -> Result<bool> {
    let mut retry = Duration::from_secs(1);
    let mut missing = false;
    loop {
        if let Some(service) = service {
            service.take_location();
        }
        let Some(location) = archive.location() else {
            return Ok(true);
        };
        if !missing {
            // A cluster of another version is the database's data.
            engine.refuse_other_majors()?;
            let deadline = Instant::now() + settings.walg_timeout;
            let listed = walg::log_holds_something(settings, config, &location, &mut || {
                if signals.stop_requested() {
                    Instant::now()
                } else {
                    deadline
                }
            });
            if signals.stop_requested() {
                return Ok(false);
            }
            match listed {
                Ok(false) => {
                    archive.record(None);
                    return Ok(true);
                }
                Ok(true) => {
                    log::info(
                        "the volume has no data directory, but the database has run before: no engine is started",
                    );
                    archive.set_data_missing();
                    missing = true;
                }
                Err(e) => {
                    log::info(&format!(
                        "whether the database has run before cannot be seen, it is tried again: {e}"
                    ));
                    archive.record(Some(e.reason));
                    if let Some(service) = service {
                        service.restore.waits_for_the_archive(e.reason);
                    }
                }
            }
        }
        let until = Instant::now() + retry;
        retry = (retry * 2).min(LIST_RETRY_MAX);
        while Instant::now() < until {
            if signals.stop_requested() {
                return Ok(false);
            }
            if let Some(service) = service {
                service.take_location();
            }
            reap_orphans();
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Restores a new database, when the desired state asks for it. Returns `false`
/// when the agent is asked to stop, which is also how the wait after a failed
/// restore ends.
fn restore_new_database(
    settings: &Settings,
    signals: &Signals,
    config: &Config,
    engine: &mut PostgresEngine,
    service: &mut Service,
) -> Result<bool> {
    let restore = service.restore.clone();
    // A restore that was begun is never followed by an empty database.
    if restore.desired().is_none() && !engine.restore_dir().exists() {
        return Ok(true);
    }
    let stopping = signals.stop_flag();
    let context = restore::Context {
        settings,
        config,
        asked: restore.as_ref(),
        stopping: &stopping,
        poll: &mut || {
            service.take_location();
            reap_orphans();
        },
    };
    restore::run(context, &restore, engine)
}

/// The side of an instance that tests a restore: no database is made or started,
/// no certificate asked for and no password set. Ends when the agent is asked
/// to stop.
fn run_test(
    settings: &Settings,
    signals: &Signals,
    config: &Config,
    engine: &mut PostgresEngine,
    test: &RestoreTest,
) -> Result<i32> {
    let stopping = signals.stop_flag();
    let context = restore::Context {
        settings,
        config,
        asked: test,
        stopping: &stopping,
        poll: &mut || {
            // The reporter takes in what is asked for as it reads it.
            reap_orphans();
        },
    };
    restore_test::run(context, test, engine)?;
    log::info("asked to stop");
    Ok(0)
}

fn finish(engine: &mut PostgresEngine) -> Result<i32> {
    log::info("asked to stop");
    engine.stop()?;
    Ok(0)
}

/// The database service's side of the running agent.
struct Service {
    handle: Handle,
    admin: AdminPassword,
    /// `None` until it is asked for.
    certificate: Option<ServedCertificate>,
    /// What the certificate is asked for with, until then.
    certifier: Option<(Client, Option<Certificate>)>,
    /// Set when the engine can be measured.
    engine_ready: Arc<AtomicBool>,
    engine: String,
    major: String,
    seen: u64,
    archive: Arc<Archive>,
    backups: Arc<Backups>,
    restore: Arc<Restore>,
    /// Parameters the engine refused: not tried again until they change.
    refused: Option<Parameters>,
    /// The last desired state seen was for another version.
    other_version: bool,
}

impl Service {
    fn start(
        settings: &Settings,
        config: &Config,
        signals: &Signals,
        failed_logins: Arc<AtomicU64>,
        work: Work,
    ) -> Result<Option<Self>> {
        let Work {
            archive,
            backups,
            restore,
            test,
        } = work;
        let Some(service) = &config.service else {
            return Ok(None);
        };
        let client = Client::new(service, REQUEST_TIMEOUT)?;
        let engine_ready = Arc::new(AtomicBool::new(false));
        let mut measured = select_engine(settings, config, Arc::default())?;
        let sampler = Sampler::start(
            settings.data_root.clone(),
            Box::new(move |timeout| measured.measure(timeout)),
            engine_ready.clone(),
            failed_logins,
        )
        .map_err(Error::io("start measuring"))?;
        // An engine of the reporter's own: it only asks, while this one starts or stops.
        let source = Observer {
            engine: select_engine(settings, config, Arc::default())?,
            version: None,
            sampler,
            archive: archive.clone(),
            backups: backups.clone(),
            restore: restore.clone(),
            test,
            major: settings.major.to_string(),
        };
        let certifier = (
            Client::new(service, REQUEST_TIMEOUT)?,
            source.engine.stored_certificate(),
        );
        let admin = AdminPassword::new(source.engine.has_service_admin());
        let handle = service::spawn(
            client,
            Box::new(source),
            (settings.engine.clone(), settings.major),
            signals.stop_flag(),
            Timings::default(),
            Box::new(log::info),
        );
        Ok(Some(Self {
            handle,
            admin,
            certificate: None,
            certifier: Some(certifier),
            engine_ready,
            engine: settings.engine.clone(),
            major: settings.major.to_string(),
            seen: 0,
            archive,
            backups,
            restore,
            refused: None,
            other_version: false,
        }))
    }

    /// Asks for the certificate from now on.
    fn start_certificate(&mut self) {
        if let Some((client, stored)) = self.certifier.take() {
            self.certificate = Some(ServedCertificate::start(client, stored));
        }
    }

    fn apply_certificate(&mut self, engine: &mut PostgresEngine) {
        if let Some(certificate) = &mut self.certificate {
            certificate.apply(engine, &self.handle);
        }
    }

    /// What the engine did until now, while it was set up, is in no counter:
    /// its statistics are first read from here on, and the failed logins its
    /// log held are dropped.
    fn count_the_engine_from_now(&self, failed_logins: &AtomicU64) {
        failed_logins.store(0, Ordering::SeqCst);
        self.engine_ready.store(true, Ordering::SeqCst);
    }

    /// Whether a desired state for this image has been read and not yet applied.
    fn has_desired(&mut self) -> bool {
        let mut seen = self.seen;
        self.handle
            .newer_than(&mut seen)
            .is_some_and(|d| self.is_for_this_image(&d))
    }

    /// Takes in the backup location, the backups and the restore of the last
    /// desired state read, and leaves the rest of it for `apply`.
    fn take_location(&mut self) {
        let mut seen = self.seen;
        if let Some(desired) = self.handle.newer_than(&mut seen)
            && self.is_for_this_image(&desired)
            && desired.restore_test.is_none()
        {
            self.archive.desire(desired.backup_location.as_ref());
            self.backups.desire(&desired.backups);
            self.restore.desire(desired.restore.as_ref());
            self.restore
                .desire_admin(desired.admin.as_ref().map(|a| a.user.as_str()));
        }
    }

    fn is_for_this_image(&mut self, desired: &DesiredState) -> bool {
        if desired.engine != self.engine {
            return false;
        }
        let same = desired.engine_version == self.major;
        if !same && !self.other_version {
            log::info(&format!(
                "the desired state is for another version than {}: nothing is changed",
                self.major
            ));
        }
        self.other_version = !same;
        same
    }

    /// Makes the engine match a desired state read since the last call.
    fn apply(&mut self, engine: &mut PostgresEngine) {
        let Some(desired) = self.handle.newer_than(&mut self.seen) else {
            return;
        };
        if !self.is_for_this_image(&desired) || desired.restore_test.is_some() {
            return;
        }
        self.archive.desire(desired.backup_location.as_ref());
        self.backups.desire(&desired.backups);
        self.restore.desire(desired.restore.as_ref());
        self.admin.desire(desired.admin.as_ref());
        let parameters = desired.parameter_texts();
        if self.refused.as_ref() == Some(&parameters) {
            return;
        }
        match engine.apply_parameters(&parameters) {
            Ok(outcome) => {
                if outcome != ApplyOutcome::default() {
                    log::info(&format!(
                        "parameters: reloaded {:?}, restart required {:?}, on the next start {:?}",
                        outcome.reloaded, outcome.restart_required, outcome.on_next_start
                    ));
                }
                self.refused = None;
                self.handle.set_degraded(false);
            }
            Err(e) => {
                log::info(&format!(
                    "the desired parameters are not applied, the engine keeps the last accepted ones: {e}"
                ));
                // Any other failure may pass: the next desired state read tries again.
                self.refused = matches!(e, Error::Invalid(_)).then_some(parameters);
                self.handle.set_degraded(true);
            }
        }
    }
}

/// What the reporter asks the engine.
struct Observer {
    engine: PostgresEngine,
    /// The last version the engine gave.
    version: Option<String>,
    sampler: Sampler,
    archive: Arc<Archive>,
    backups: Arc<Backups>,
    restore: Arc<Restore>,
    test: Arc<RestoreTest>,
    major: String,
}

impl Source for Observer {
    fn archive(&mut self) -> Option<ArchiveReport> {
        self.archive.report()
    }

    fn backups(&mut self) -> Option<Vec<BackupReport>> {
        self.backups.report()
    }

    fn restore(&mut self) -> Option<RestoreReport> {
        self.restore.report()
    }

    fn restore_not_made(&mut self) -> bool {
        self.restore.is_not_made()
    }

    fn restore_test(&mut self) -> Option<TestReport> {
        self.test.report()
    }

    fn read(&mut self, desired: &DesiredState) {
        if desired.engine_version == self.major {
            self.test.desire(desired.restore_test.as_ref());
        }
    }

    fn request_measurements(&mut self) {
        self.sampler.request();
    }

    fn take_measurements(&mut self) -> Option<Measurements> {
        self.sampler.take()
    }

    fn state(&mut self) -> RunState {
        self.test
            .run_state()
            .or_else(|| self.restore.run_state())
            .unwrap_or_else(|| self.engine.run_state().unwrap_or(RunState::Stopped))
    }

    fn details(&mut self) -> Details {
        match self.engine.status() {
            Ok(status) => {
                self.version = status.version.clone();
                Details {
                    version: status.version,
                    pending_restart: status.pending_restart,
                    failed: false,
                }
            }
            Err(_) => Details {
                version: self
                    .version
                    .clone()
                    .or_else(|| self.engine.program_version().ok()),
                pending_restart: Vec::new(),
                failed: true,
            },
        }
    }
}

fn reload(
    settings: &Settings,
    engine: &mut PostgresEngine,
    // Without a database service, the parameters are the file's.
    file_parameters: bool,
    // The password is the database service's: the file's is not read.
    managed_admin: bool,
    last: &Option<(String, ScramVerifier)>,
) -> Result<Option<(String, ScramVerifier)>> {
    let config = Config::load(&settings.config_path)?;
    let applied = if file_parameters {
        engine.apply_parameters(&config.parameter_texts())
    } else {
        Ok(ApplyOutcome::default())
    };
    if file_parameters && let Ok(outcome) = &applied {
        log::info(&format!(
            "parameters: reloaded {:?}, restart required {:?}",
            outcome.reloaded, outcome.restart_required
        ));
    }
    // Whatever became of the parameters: a new password does not wait for them.
    let admin = config.admin_hash()?;
    if let Some((user, hash)) = &admin
        && !managed_admin
        && last != &admin
    {
        engine.set_admin_user(user);
        engine.set_admin_hash(hash)?;
        log::info("the admin password hash was set");
    }
    applied?;
    Ok(admin.or_else(|| last.clone()))
}

/// As process 1 the agent is the parent of everything its children leave behind.
fn reap_orphans() {
    // SAFETY: getpid cannot fail.
    if unsafe { libc::getpid() } != 1 {
        return;
    }
    // The engine's own status is read by `try_wait` before this runs; what is
    // left to take belongs to no one.
    proc::reap_orphans();
}
