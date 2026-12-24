//! AgentSync terminal application, persistence, and agent integrations.
//!
//! Agent-specific filesystem knowledge stays behind
//! [`agent::AgentAdapter`].

pub mod agent;
pub mod autostart;
pub mod background;
pub mod config;
pub mod db;
pub mod history;
mod merge;
pub mod model;
pub mod operation;
pub mod project;
pub mod schedule;
pub mod service;
mod sessions;
pub mod tui;
