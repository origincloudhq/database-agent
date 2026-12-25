//! The agent as the container's process 1: starts the engine, keeps it
//! running, and stops it on `SIGTERM`.

use crate::config::Config;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::instance::Instance;
use crate::log;
use crate::postgres::PostgresEngine;
use crate::scram::ScramVerifier;
use crate::settings::Settings;
use crate::signals::Signals;
use crate::walg;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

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

/// Runs until the engine is stopped. Returns the exit code of the process.
pub fn run(settings: &Settings, signals: &Signals) -> Result<i32> {
    let config = Config::load(&settings.config_path)?;
    let admin = config.admin_hash()?;
    let mut engine = select_engine(settings, &config, signals.stop_flag())?;

    let started = (|| -> Result<()> {
        engine.initialize()?;
        match engine.apply_parameters(&config.parameter_texts()) {
            Ok(_) => {}
            // As at a reload: a refused change leaves the parameters as they were.
            Err(e @ Error::Invalid(_)) => log::info(&format!(
                "the parameters are refused, the engine starts with the last accepted ones: {e}"
            )),
            Err(e) => return Err(e),
        }
        // Before the engine accepts writes: a broken backup path shows at once.
        // It is reported and the engine starts: a database that is down helps no one.
        if let Some(backup) = &config.backup {
            match walg::check(settings, backup) {
                Ok(()) => log::info("the backup location takes uploads"),
                Err(e) => log::info(&format!("the check of the backup location failed: {e}")),
            }
        }
        engine.start()?;
        if let Some((_, hash)) = &admin {
            log::step("admin");
            engine.set_admin_hash(hash)?;
        }
        Ok(())
    })();
    match started {
        Ok(()) => log::info("the engine runs"),
        Err(Error::Interrupted) => return finish(&mut engine),
        Err(e) => {
            // Stop what is running, so that the exit leaves a clean cluster.
            let _ = engine.stop();
            return Err(e);
        }
    }

    let mut last_admin = admin;
    loop {
        if signals.stop_requested() {
            return finish(&mut engine);
        }
        if signals.take_reload() {
            match reload(settings, &mut engine, &last_admin) {
                Ok(a) => last_admin = a,
                Err(e) => log::info(&format!(
                    "reading the configuration again failed, the engine keeps what it has: {e}"
                )),
            }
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

fn finish(engine: &mut PostgresEngine) -> Result<i32> {
    log::info("asked to stop");
    engine.stop()?;
    Ok(0)
}

fn reload(
    settings: &Settings,
    engine: &mut PostgresEngine,
    last: &Option<(String, ScramVerifier)>,
) -> Result<Option<(String, ScramVerifier)>> {
    let config = Config::load(&settings.config_path)?;
    let applied = engine.apply_parameters(&config.parameter_texts());
    if let Ok(outcome) = &applied {
        log::info(&format!(
            "parameters: reloaded {:?}, restart required {:?}",
            outcome.reloaded, outcome.restart_required
        ));
    }
    // Whatever became of the parameters: a new password does not wait for them.
    let admin = config.admin_hash()?;
    if let Some((user, hash)) = &admin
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
    // left here belongs to no one.
    let mut status = 0;
    // SAFETY: waitpid with WNOHANG and a valid out pointer.
    while unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } > 0 {}
}
