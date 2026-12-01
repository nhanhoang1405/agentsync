//! Agent adapters isolate filesystem conventions from the sync engine.
//!

mod claude;
mod codex;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Result;

use crate::model::{AgentName, LocalResource, RemoteResource, ResourceSelection, SyncContext};

pub use claude::ClaudeAdapter;
pub use codex::CodexAdapter;
pub(crate) use codex::slash_path as archive_path;

#[derive(Debug, Default)]
pub struct Discovery {
    pub resources: Vec<LocalResource>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteOutcome {
    Created,
    Updated,
    MetadataUpdated,
    Unchanged,
}

pub trait AgentAdapter {
    fn name(&self) -> AgentName;
    fn home(&self) -> &Path;
    /// Return existing project roots known to the agent's local state.
    fn known_project_roots(&self) -> Result<Vec<PathBuf>>;
    fn desired_modified_at(&self, resource: &RemoteResource) -> Option<SystemTime> {
        resource.modified_at
    }
    fn discover(&self, context: &SyncContext, selection: ResourceSelection) -> Result<Discovery>;
    fn write(&self, context: &SyncContext, resource: &RemoteResource) -> Result<WriteOutcome>;
    fn destination(&self, context: &SyncContext, resource: &RemoteResource) -> Result<PathBuf>;
}

pub fn adapter(name: AgentName) -> Result<Box<dyn AgentAdapter>> {
    match name {
        AgentName::Codex => Ok(Box::new(CodexAdapter::new()?)),
        AgentName::Claude => Ok(Box::new(ClaudeAdapter::new()?)),
    }
}

fn project_roots(candidates: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let user_home =
        directories::BaseDirs::new().map(|directories| directories.home_dir().to_path_buf());
    let mut roots = BTreeSet::new();
    for candidate in candidates {
        let Ok(candidate) = fs::canonicalize(candidate) else {
            continue;
        };
        if !candidate.is_dir() {
            continue;
        }
        let root = candidate
            .ancestors()
            .find(|path| path.join(".git").exists())
            .unwrap_or(&candidate)
            .to_path_buf();
        if root.parent().is_some() && user_home.as_ref() != Some(&root) {
            roots.insert(root);
        }
    }
    roots.into_iter().collect()
}
