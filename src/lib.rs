//! AgentSync terminal application, persistence, and agent integrations.
//!
//! Filesystem conventions stay in [`agent`].

pub mod agent;
pub mod autostart;
pub mod background;
pub mod config;
pub mod db;
mod documents;
mod exclusion;
pub mod history;
mod manifest;
mod merge;
pub mod model;
pub mod operation;
pub mod project;
pub mod schedule;
pub mod service;
mod sessions;
pub mod tui;
mod workspace;
