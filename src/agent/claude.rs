//! Claude Code filesystem conventions.

use std::{
    env,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use directories::BaseDirs;

use super::{
    AgentAdapter, Discovery, WriteOutcome,
    codex::{
        collect_file, collect_tree, latest_history_timestamp, path_is_within,
        reject_symlink_ancestors, session_cwd, write_file,
    },
};
use crate::model::{
    AgentName, RemoteResource, ResourceKind, ResourceSelection, Scope, SyncContext,
    validate_relative_path,
};

pub struct ClaudeAdapter {
    home: PathBuf,
}

impl ClaudeAdapter {
    pub fn new() -> Result<Self> {
        let home = match env::var_os("CLAUDE_CONFIG_DIR") {
            Some(path) => PathBuf::from(path),
            None => BaseDirs::new()
                .context("could not locate the user home directory")?
                .home_dir()
                .join(".claude"),
        };
        Ok(Self { home })
    }
}

impl AgentAdapter for ClaudeAdapter {
    fn name(&self) -> AgentName {
        AgentName::Claude
    }

    fn home(&self) -> &Path {
        &self.home
    }

    fn known_project_roots(&self) -> Result<Vec<PathBuf>> {
        let root = self.home.join("projects");
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let mut candidates = Vec::new();
        for entry in walkdir::WalkDir::new(&root)
            .min_depth(2)
            .max_depth(2)
            .follow_links(false)
            .follow_root_links(false)
        {
            let entry = entry.with_context(|| format!("could not scan {}", root.display()))?;
            if entry.file_type().is_file()
                && is_jsonl(entry.path())
                && let Some(cwd) = session_cwd(entry.path())
            {
                candidates.push(cwd);
            }
        }
        Ok(super::project_roots(candidates))
    }

    fn discover(&self, context: &SyncContext, selection: ResourceSelection) -> Result<Discovery> {
        let mut discovery = Discovery::default();
        if selection.includes(ResourceKind::Skills) {
            let (root, directory, archive) = match context.scope {
                Scope::Global => (&self.home, "skills", "skills"),
                Scope::Project => (&context.project_root, ".claude/skills", ".agents/skills"),
            };
            let directory = root.join(directory);
            reject_symlink_ancestors(root, &directory)?;
            collect_tree(
                &directory,
                Path::new(archive),
                ResourceKind::Skills,
                &mut discovery,
                |entry| entry.file_name() != ".system",
                |_| true,
            )?;
        }
        if selection.includes(ResourceKind::Histories) {
            let history = self.home.join("history.jsonl");
            if context.scope == Scope::Global
                && history
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file())
            {
                collect_file(
                    &history,
                    "claude/history.jsonl".into(),
                    ResourceKind::Histories,
                    &mut discovery,
                )?;
            }
            let projects = self.home.join("projects");
            collect_tree(
                &projects,
                Path::new("claude/projects"),
                ResourceKind::Histories,
                &mut discovery,
                |entry| entry.depth() <= 1,
                |path| {
                    is_jsonl(path)
                        && path.parent() != Some(&projects)
                        && (context.scope == Scope::Global
                            || session_cwd(path)
                                .is_some_and(|cwd| path_is_within(&cwd, &context.project_root)))
                },
            )?;
        }
        Ok(discovery)
    }

    fn destination(&self, context: &SyncContext, resource: &RemoteResource) -> Result<PathBuf> {
        validate_relative_path(&resource.path)?;
        match (context.scope, resource.kind) {
            (Scope::Global, ResourceKind::Skills)
                if resource.path.starts_with("skills/")
                    && !resource.path.starts_with("skills/.system/") =>
            {
                Ok(self.home.join(&resource.path))
            }
            (Scope::Project, ResourceKind::Skills) => {
                let suffix = resource
                    .path
                    .strip_prefix(".agents/skills/")
                    .or_else(|| resource.path.strip_prefix(".codex/skills/"))
                    .context("invalid Claude project skill path")?;
                Ok(context.project_root.join(".claude/skills").join(suffix))
            }
            (scope, ResourceKind::Histories) => {
                let relative = resource
                    .path
                    .strip_prefix("claude/")
                    .context("invalid Claude history path")?;
                let path = Path::new(relative);
                if (scope == Scope::Global && relative == "history.jsonl")
                    || (relative.starts_with("projects/")
                        && path.components().count() == 3
                        && is_jsonl(path))
                {
                    return Ok(self.home.join(path));
                }
                bail!("invalid Claude history path");
            }
            _ => bail!("invalid Claude resource path"),
        }
    }

    fn desired_modified_at(&self, resource: &RemoteResource) -> Option<SystemTime> {
        resource.modified_at.or_else(|| {
            (resource.kind == ResourceKind::Histories)
                .then(|| latest_history_timestamp(&resource.content))
                .flatten()
        })
    }

    fn write(&self, context: &SyncContext, resource: &RemoteResource) -> Result<WriteOutcome> {
        let root = match (context.scope, resource.kind) {
            (Scope::Project, ResourceKind::Skills) => &context.project_root,
            _ => &self.home,
        };
        let destination = self.destination(context, resource)?;
        reject_symlink_ancestors(root, &destination)?;
        write_file(&destination, resource, self.desired_modified_at(resource))
    }
}

pub(crate) fn is_jsonl(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "jsonl")
}
