use origin_database_agent::agent;
use origin_database_agent::backup;
use origin_database_agent::config::{Config, ParamValue};
use origin_database_agent::engine::Engine;
use origin_database_agent::error::{Error, Result};
use origin_database_agent::restore;
use origin_database_agent::scram::ScramVerifier;
use origin_database_agent::settings::Settings;
use origin_database_agent::{log, privs, signals::Signals};
use std::collections::BTreeMap;
use std::io::Read;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

const USAGE: &str = "usage: origin-database-agent <command>

  run                      run the engine as the container's process 1 (the image's command)
  status                   print the engine's status as JSON
  apply-parameters <file>  make the JSON object in <file> (or - for stdin) the customer's parameters
  set-admin-hash           read the admin password's SCRAM-SHA-256 verifier from stdin and set it
  archive-segment <file>   archive a file of the log (the engine's archive_command)
  restore-segment <file> <to>  fetch a file of the source's log (a restore's restore_command)
  version
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    if matches!(command, Some("version" | "--version")) {
        println!("origin-database-agent {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if !matches!(
        command,
        Some(
            "run"
                | "status"
                | "apply-parameters"
                | "set-admin-hash"
                | "archive-segment"
                | "restore-segment"
        )
    ) {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }
    // First thing, before any thread: the signal mask is inherited. Only the
    // process that runs the engine takes over the signals.
    let signals = if command == Some("run") {
        Signals::install()
    } else {
        Signals::default()
    };
    match dispatch(&args, &signals) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            log::info(&format!("error: {e}"));
            match command {
                // Never taken for the end of the log.
                Some("restore-segment") => ExitCode::from(126),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

fn dispatch(args: &[String], signals: &Signals) -> Result<u8> {
    let settings = Settings::from_env()?;
    if args[0] == "run" {
        privs::prepare_directories(&settings)?;
    }
    privs::drop_root(&settings)?;

    if args[0] == "run" {
        log::info(&format!("{} {} starting", settings.engine, settings.major));
        return agent::run(&settings, signals).map(|c| c as u8);
    }

    if args[0] == "archive-segment" {
        let file = args
            .get(1)
            .ok_or_else(|| Error::Invalid("archive-segment needs a file".into()))?;
        return Ok(u8::from(!backup::archive_segment(&settings, file)?));
    }

    if args[0] == "restore-segment" {
        let [_, file, to] = args else {
            return Err(Error::Invalid(
                "restore-segment needs a file and a place".into(),
            ));
        };
        // 1 says that there is no such file, which ends the log. An error says
        // nothing of that: with more than 125 the engine gives up instead.
        return Ok(match restore::restore_segment(&settings, file, to) {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(e) => {
                log::info(&format!("error: {e}"));
                126
            }
        });
    }

    let config = Config::load(&settings.config_path)?;
    let mut engine = agent::select_engine(&settings, &config, Arc::new(AtomicBool::new(false)))?;
    match args[0].as_str() {
        "status" => print_json(&engine.status()?),
        "apply-parameters" => {
            let path = args
                .get(1)
                .ok_or_else(|| Error::Invalid("apply-parameters needs a file".into()))?;
            let text = if path == "-" {
                read_stdin()?
            } else {
                std::fs::read_to_string(path).map_err(Error::io(format!("read {path}")))?
            };
            // serde_json's message quotes values: only the position is kept.
            let values: BTreeMap<String, ParamValue> =
                serde_json::from_str(&text).map_err(|e| {
                    Error::Invalid(format!(
                        "the parameters are not a JSON object of booleans, numbers and strings (line {}, column {})",
                        e.line(),
                        e.column()
                    ))
                })?;
            let parameters = values.into_iter().map(|(k, v)| (k, v.to_text())).collect();
            print_json(&engine.apply_parameters(&parameters)?)
        }
        "set-admin-hash" => {
            let hash = ScramVerifier::parse(read_stdin()?.trim())?;
            engine.set_admin_hash(&hash)?;
            log::info("the admin password hash was set");
        }
        _ => unreachable!("checked in main"),
    }
    Ok(0)
}

fn read_stdin() -> Result<String> {
    let mut s = String::new();
    std::io::stdin()
        .read_to_string(&mut s)
        .map_err(Error::io("read stdin"))?;
    Ok(s)
}

fn print_json<T: serde::Serialize>(value: &T) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).expect("plain data")
    );
}
