//! AgentSync terminal application, persistence, and agent integrations.
//!
//! Agent-specific filesystem knowledge stays behind
//! [`agent::AgentAdapter`].

pub mod agent;
pub mod background;
pub mod config;
pub mod db;
pub mod history;
pub mod model;
pub mod operation;
pub mod project;
pub mod service;
mod sessions;
pub mod tui;
