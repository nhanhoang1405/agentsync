//! Filesystem conventions, kept apart from the sync engine.

mod claude;
mod configuration;
mod files;
mod instructions;

use std::{collections::BTreeSet, path::PathBuf};

use crate::model::LocalResource;

pub use claude::ClaudeAdapter;
pub(crate) use claude::{is_managed_skill_path, is_session_id, project_directory_name};
pub use configuration::{ConfigurationAdapter, MissingPlugin};
pub(crate) use files::{reject_symlink_ancestors, session_cwd, slash_path as archive_path};
pub use instructions::InstructionsAdapter;
pub(crate) use instructions::PATHSPECS as INSTRUCTION_PATHSPECS;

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

fn project_roots(candidates: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let user_home =
        directories::BaseDirs::new().map(|directories| directories.home_dir().to_path_buf());
    let mut roots = BTreeSet::new();
    for candidate in candidates {
        let Ok(candidate) = crate::project::canonicalize(&candidate) else {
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
