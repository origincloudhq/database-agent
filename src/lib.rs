//! The agent of Origin Cloud's managed databases: it runs the database engine
//! inside its container. See the README.

pub mod agent;
pub mod config;
pub mod engine;
pub mod error;
pub mod instance;
pub mod log;
pub mod postgres;
pub mod privs;
pub mod proc;
pub mod scram;
pub mod service;
pub mod settings;
pub mod signals;
pub mod walg;
