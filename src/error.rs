//! The agent's one error type.

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    /// A system call or file operation failed; `context` says what was being done.
    Io { context: String, source: io::Error },
    /// The agent's configuration or environment is wrong.
    Config(String),
    /// An input the caller gave is not acceptable (a parameter, a password hash).
    Invalid(String),
    /// The engine, or a program of the engine, failed.
    Engine(String),
    /// The agent was asked to stop while it was working.
    Interrupted,
    /// A method of the `Engine` interface that a later issue implements.
    NotImplemented(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// `map_err(Error::io("create /run/postgresql"))`
    pub fn io(context: impl Into<String>) -> impl FnOnce(io::Error) -> Error {
        let context = context.into();
        move |source| Error::Io { context, source }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { context, source } => write!(f, "{context}: {source}"),
            Error::Config(m) | Error::Invalid(m) | Error::Engine(m) => f.write_str(m),
            Error::Interrupted => f.write_str("interrupted by a request to stop"),
            Error::NotImplemented(what) => write!(f, "{what} is not implemented yet"),
        }
    }
}

impl std::error::Error for Error {}
