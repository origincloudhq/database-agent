//! The agent of Origin Cloud's managed databases: it runs the database engine
//! inside its container. See the README.

pub mod agent;
pub mod backup;
pub mod certificate;
pub mod config;
pub mod crypto;
pub mod engine;
pub mod error;
pub mod files;
pub mod instance;
pub mod log;
pub mod measure;
pub mod postgres;
pub mod privs;
pub mod proc;
pub mod restore;
pub mod restore_test;
pub mod scram;
pub mod service;
pub mod settings;
pub mod signals;
pub mod time;
pub mod walg;
