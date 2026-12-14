//! Persistence and configuration framework for OpenGuardrails.
//!
//! Mirrors Bifrost's `framework/` module (configstore, logstore, vectorstore, …).

pub mod appdir;
pub mod config;
pub mod configstore;
pub mod db;
pub mod learningstore;
pub mod logstore;
pub mod projects;
pub mod replication;
pub mod responsestore;
pub mod skillstore;
pub mod vectorstore;
