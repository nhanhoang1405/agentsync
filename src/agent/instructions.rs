//! `AGENTS.md` instruction files: the global file in the Codex home and the
//! files at a project's root and in its subdirectories.

use std::{
    env,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use directories::BaseDirs;
use walkdir::DirEntry;

use super::{
    Discovery, WriteOutcome,
    files::{collect_file, collect_tree, reject_symlink_ancestors, write_file},
};
use crate::model::{RemoteResource, ResourceKind, Scope, SyncContext, validate_relative_path};

pub const FILE_NAME: &str = "AGENTS.md";

/// Directories that hold dependencies or build output rather than instructions.
const SKIPPED_DIRECTORIES: [&str; 6] = [
    "node_modules",
    "target",
    "dist",
    "vendor",
    "venv",
    "__pycache__",
];

pub struct InstructionsAdapter {
    home: PathBuf,
}

impl InstructionsAdapter {
    /// The global file lives in `$CODEX_HOME`, `~/.codex` by default.
    pub fn new() -> Result<Self> {
        let home = match env::var_os("CODEX_HOME") {
            Some(path) => PathBuf::from(path),
            None => BaseDirs::new()
                .context("could not locate the user home directory")?
                .home_dir()
                .join(".codex"),
        };
        Ok(Self { home })
    }

    #[cfg(test)]
    pub(crate) fn with_home(home: PathBuf) -> Self {
        Self { home }
    }

    pub fn global_file(&self) -> PathBuf {
        self.home.join(FILE_NAME)
    }

    pub fn discover(&self, context: &SyncContext, discovery: &mut Discovery) -> Result<()> {
        match context.scope {
            Scope::Global => {
                let path = self.global_file();
                if path
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file())
                {
                    collect_file(
                        &path,
                        FILE_NAME.into(),
                        ResourceKind::Instructions,
                        discovery,
                    )?;
                }
                Ok(())
            }
            Scope::Project => collect_tree(
                &context.project_root,
                Path::new(""),
                ResourceKind::Instructions,
                discovery,
                |entry| entry.depth() == 0 || is_project_directory(entry),
                |path| path.file_name().is_some_and(|name| name == FILE_NAME),
            ),
        }
    }

    pub fn destination(&self, context: &SyncContext, resource: &RemoteResource) -> Result<PathBuf> {
        validate_relative_path(&resource.path)?;
        match context.scope {
            Scope::Global if resource.path == FILE_NAME => Ok(self.global_file()),
            Scope::Project if valid_project_path(&resource.path) => {
                Ok(context.project_root.join(&resource.path))
            }
            scope => bail!(
                "remote instructions path `{}` is invalid for {scope} scope",
                resource.path
            ),
        }
    }

    pub fn write(&self, context: &SyncContext, resource: &RemoteResource) -> Result<WriteOutcome> {
        let root = match context.scope {
            Scope::Global => &self.home,
            Scope::Project => &context.project_root,
        };
        let destination = self.destination(context, resource)?;
        reject_symlink_ancestors(root, &destination)?;
        write_file(&destination, resource, resource.modified_at)
    }
}

/// Accept `AGENTS.md` at the root or in a visible, non-dependency subdirectory.
fn valid_project_path(path: &str) -> bool {
    let mut parts = path.split('/').collect::<Vec<_>>();
    parts.pop() == Some(FILE_NAME)
        && parts
            .iter()
            .all(|part| !part.starts_with('.') && !SKIPPED_DIRECTORIES.contains(part))
}

/// Skip hidden folders (including `.git`), dependency and build folders, and
/// nested repositories, which are projects of their own.
fn is_project_directory(entry: &DirEntry) -> bool {
    let Some(name) = entry.file_name().to_str() else {
        return false;
    };
    !name.starts_with('.')
        && !SKIPPED_DIRECTORIES.contains(&name)
        && !entry.path().join(".git").exists()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::model::{Visibility, sha256};

    fn remote(path: &str) -> RemoteResource {
        RemoteResource {
            kind: ResourceKind::Instructions,
            path: path.into(),
            content: b"# Rules\n".to_vec(),
            sha256: sha256(b"# Rules\n"),
            visibility: Visibility::Private,
            author_email: "author@example.com".into(),
            sync_version: 1,
            modified_at: None,
        }
    }

    fn context(scope: Scope, root: &Path) -> SyncContext {
        SyncContext {
            scope,
            project_root: root.to_path_buf(),
            project_key: "git-test".into(),
        }
    }

    #[test]
    fn project_discovery_finds_root_and_nested_files_only() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("app");
        for path in [
            "AGENTS.md",
            "crates/core/AGENTS.md",
            "crates/core/README.md",
            "node_modules/pkg/AGENTS.md",
            ".github/AGENTS.md",
            "vendored/AGENTS.md",
        ] {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "rules").unwrap();
        }
        fs::create_dir_all(root.join("vendored/.git")).unwrap();
        let adapter = InstructionsAdapter::with_home(temporary.path().join("codex"));
        let mut discovery = Discovery::default();
        adapter
            .discover(&context(Scope::Project, &root), &mut discovery)
            .unwrap();
        let mut paths = discovery
            .resources
            .iter()
            .map(|resource| resource.path.as_str())
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(paths, ["AGENTS.md", "crates/core/AGENTS.md"]);
    }

    #[test]
    fn global_file_lives_in_the_codex_home() {
        let temporary = tempfile::tempdir().unwrap();
        let adapter = InstructionsAdapter::with_home(temporary.path().join("codex"));
        let global = context(Scope::Global, temporary.path());
        let mut discovery = Discovery::default();
        adapter.discover(&global, &mut discovery).unwrap();
        assert!(discovery.resources.is_empty());

        assert_eq!(
            adapter.write(&global, &remote("AGENTS.md")).unwrap(),
            WriteOutcome::Created
        );
        assert_eq!(
            fs::read_to_string(temporary.path().join("codex/AGENTS.md")).unwrap(),
            "# Rules\n"
        );
        adapter.discover(&global, &mut discovery).unwrap();
        assert_eq!(discovery.resources[0].path, "AGENTS.md");
        assert!(
            adapter
                .destination(&global, &remote("sub/AGENTS.md"))
                .is_err()
        );
    }

    #[test]
    fn remote_paths_must_name_an_agents_file_in_the_project() {
        let temporary = tempfile::tempdir().unwrap();
        let adapter = InstructionsAdapter::with_home(temporary.path().join("codex"));
        let project = context(Scope::Project, temporary.path());
        assert_eq!(
            adapter
                .destination(&project, &remote("docs/AGENTS.md"))
                .unwrap(),
            temporary.path().join("docs/AGENTS.md")
        );
        for invalid in [
            "README.md",
            "../AGENTS.md",
            ".git/AGENTS.md",
            "node_modules/x/AGENTS.md",
            "/etc/AGENTS.md",
        ] {
            assert!(
                adapter.destination(&project, &remote(invalid)).is_err(),
                "{invalid}"
            );
        }
    }
}
