//! Instruction files: `CLAUDE.md` in the Claude home, and the `CLAUDE.md`,
//! `CLAUDE.local.md` and `AGENTS.md` files of a project and its subdirectories.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use walkdir::DirEntry;

use super::{
    Discovery, WriteOutcome,
    files::{collect_file, collect_tree, reject_symlink_ancestors, write_file},
};
use crate::model::{RemoteResource, ResourceKind, Scope, SyncContext, validate_relative_path};

const GLOBAL_FILE: &str = "CLAUDE.md";
const PROJECT_FILES: [&str; 3] = ["CLAUDE.md", "CLAUDE.local.md", "AGENTS.md"];
/// The one instruction file read from a hidden folder.
const NESTED_FILE: &str = ".claude/CLAUDE.md";
/// Git pathspecs that cover every project instruction file.
pub(crate) const PATHSPECS: [&str; 3] = [
    ":(glob)**/CLAUDE.md",
    ":(glob)**/CLAUDE.local.md",
    ":(glob)**/AGENTS.md",
];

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
    /// `home` is the Claude configuration directory.
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }

    fn global_file(&self) -> PathBuf {
        self.home.join(GLOBAL_FILE)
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
                        GLOBAL_FILE.into(),
                        ResourceKind::Instructions,
                        discovery,
                    )?;
                }
                Ok(())
            }
            Scope::Project => {
                let nested = context.project_root.join(NESTED_FILE);
                if nested
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file())
                {
                    collect_file(
                        &nested,
                        NESTED_FILE.into(),
                        ResourceKind::Instructions,
                        discovery,
                    )?;
                }
                collect_tree(
                    &context.project_root,
                    Path::new(""),
                    ResourceKind::Instructions,
                    discovery,
                    |entry| entry.depth() == 0 || is_project_directory(entry),
                    |path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| PROJECT_FILES.contains(&name))
                    },
                )
            }
        }
    }

    pub fn destination(&self, context: &SyncContext, resource: &RemoteResource) -> Result<PathBuf> {
        validate_relative_path(&resource.path)?;
        match context.scope {
            Scope::Global if resource.path == GLOBAL_FILE => Ok(self.global_file()),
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
    path == NESTED_FILE
        || parts
            .pop()
            .is_some_and(|name| PROJECT_FILES.contains(&name))
            && parts
                .iter()
                .all(|part| !part.starts_with('.') && !SKIPPED_DIRECTORIES.contains(part))
}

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
            size: 0,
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
            "CLAUDE.local.md",
            ".claude/CLAUDE.md",
            ".claude/worktrees/x/CLAUDE.md",
            "crates/core/CLAUDE.md",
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
        let adapter = InstructionsAdapter::new(temporary.path().join("claude"));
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
        assert_eq!(
            paths,
            [
                ".claude/CLAUDE.md",
                "AGENTS.md",
                "CLAUDE.local.md",
                "crates/core/CLAUDE.md"
            ]
        );
    }

    #[test]
    fn the_global_file_lives_in_the_claude_home() {
        let temporary = tempfile::tempdir().unwrap();
        let adapter = InstructionsAdapter::new(temporary.path().join("claude"));
        let global = context(Scope::Global, temporary.path());
        let mut discovery = Discovery::default();
        adapter.discover(&global, &mut discovery).unwrap();
        assert!(discovery.resources.is_empty());

        assert_eq!(
            adapter.write(&global, &remote("CLAUDE.md")).unwrap(),
            WriteOutcome::Created
        );
        assert_eq!(
            fs::read_to_string(temporary.path().join("claude/CLAUDE.md")).unwrap(),
            "# Rules\n"
        );
        adapter.discover(&global, &mut discovery).unwrap();
        assert_eq!(discovery.resources[0].path, "CLAUDE.md");
        for invalid in ["AGENTS.md", "sub/CLAUDE.md", "settings.json"] {
            assert!(
                adapter.destination(&global, &remote(invalid)).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn remote_paths_must_name_an_instruction_file_in_the_project() {
        let temporary = tempfile::tempdir().unwrap();
        let adapter = InstructionsAdapter::new(temporary.path().join("claude"));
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
