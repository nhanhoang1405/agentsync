//! Claude Code filesystem conventions.

use std::{
    cell::RefCell,
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use directories::BaseDirs;

use super::{
    Discovery, WriteOutcome,
    files::{
        collect_file, collect_tree, latest_history_timestamp, path_is_within,
        reject_symlink_ancestors, session_cwd, write_file,
    },
};
use crate::model::{
    LocalResource, RemoteResource, ResourceKind, ResourceSelection, Scope, SyncContext,
    validate_relative_path,
};

pub struct ClaudeAdapter {
    home: PathBuf,
    /// The checkout each archived session belongs to on this device.
    placements: RefCell<HashMap<String, PathBuf>>,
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
        Ok(Self {
            home,
            placements: RefCell::default(),
        })
    }
}

impl ClaudeAdapter {
    pub(crate) fn place_sessions(&self, placements: HashMap<String, PathBuf>) {
        self.placements.replace(placements);
    }

    /// Claude Code lists only the sessions in the folder encoding the current
    /// directory. Restore a transcript from another device into its checkout's
    /// folder, or update the copy this device already has.
    fn session_destination(&self, directory: &str, rest: &str) -> PathBuf {
        let projects = self.home.join("projects");
        let original = projects.join(directory);
        let session = rest.split('/').next().unwrap_or(rest);
        let session = session.strip_suffix(".jsonl").unwrap_or(session);
        let holds_session = |folder: &PathBuf| {
            folder.join(format!("{session}.jsonl")).is_file() || folder.join(session).is_dir()
        };
        let placed = self
            .placements
            .borrow()
            .get(session)
            .and_then(|root| self.local_project_directory(root))
            .map(|name| projects.join(name));
        let others = fs::read_dir(&projects)
            .into_iter()
            .flat_map(|entries| entries.flatten())
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path());
        placed
            .clone()
            .into_iter()
            .chain([original.clone()])
            .chain(others)
            .find(holds_session)
            .or(placed)
            .unwrap_or(original)
            .join(rest)
    }

    /// Where sessions keep notes about the repository checked out at `root`.
    fn memory_directory(&self, root: &Path) -> Option<PathBuf> {
        let project = self
            .home
            .join("projects")
            .join(self.local_project_directory(root)?);
        Some(project.join("memory"))
    }

    /// Whether this device keeps its notes about `root` in the usual folder. A
    /// link or a custom location is the user's own way to share them.
    pub(crate) fn uses_memory_directory(&self, root: &Path) -> bool {
        let relocated = fs::read(self.home.join("settings.json"))
            .ok()
            .and_then(|content| serde_json::from_slice::<serde_json::Value>(&content).ok())
            .is_some_and(|settings| settings.get("autoMemoryDirectory").is_some());
        !relocated
            && self
                .memory_directory(root)
                .is_some_and(|directory| reject_symlink_ancestors(&self.home, &directory).is_ok())
    }

    pub(crate) fn local_project_directory(&self, root: &Path) -> Option<String> {
        let name = project_directory_name(root);
        if name.len() <= MAX_DIRECTORY_NAME {
            return Some(name);
        }
        // Claude Code shortens long names with a hash suffix; reuse an existing one.
        let prefix = format!("{}-", &name[..MAX_DIRECTORY_NAME]);
        fs::read_dir(self.home.join("projects"))
            .ok()?
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .find(|candidate| candidate.starts_with(&prefix))
    }
}

impl ClaudeAdapter {
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Return existing project roots recorded in transcripts, plus the current directory.
    pub fn known_project_roots(&self) -> Result<Vec<PathBuf>> {
        let mut candidates = Vec::from_iter(env::current_dir().ok());
        let root = self.home.join("projects");
        if !root.is_dir() {
            return Ok(super::project_roots(candidates));
        }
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

    pub fn discover(
        &self,
        context: &SyncContext,
        selection: ResourceSelection,
    ) -> Result<Discovery> {
        let mut discovery = Discovery::default();
        if selection.includes(ResourceKind::Skills) {
            let (root, archive) = match context.scope {
                Scope::Global => (&self.home, "skills"),
                Scope::Project => (&context.project_root, ".claude/skills"),
            };
            let directory = root.join(archive);
            reject_symlink_ancestors(root, &directory)?;
            collect_tree(
                &directory,
                Path::new(archive),
                ResourceKind::Skills,
                &mut discovery,
                |entry| entry.depth() != 1 || !is_managed_skill_directory(entry.file_name()),
                |_| true,
            )?;
        }
        if selection.includes(ResourceKind::Memory)
            && context.scope == Scope::Project
            && let Some(directory) = self.memory_directory(&context.project_root)
        {
            collect_tree(
                &directory,
                Path::new("memory"),
                ResourceKind::Memory,
                &mut discovery,
                |entry| entry.depth() == 0 || !is_hidden(entry.path()),
                |path| !is_hidden(path),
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
            let local_directory = project_directory_name(&context.project_root);
            let owners = RefCell::new(HashMap::<PathBuf, bool>::new());
            collect_tree(
                &projects,
                Path::new("claude/projects"),
                ResourceKind::Histories,
                &mut discovery,
                |entry| match entry.depth() {
                    0 | 1 => true,
                    2 => entry.file_name().to_str().is_some_and(is_session_id),
                    3 => is_companion_directory(entry.file_name()),
                    _ => false,
                },
                |path| {
                    let Some(session) = session_file(&projects, path) else {
                        return false;
                    };
                    context.scope == Scope::Global
                        || *owners
                            .borrow_mut()
                            .entry(session.clone())
                            .or_insert_with(|| {
                                session.parent().and_then(Path::file_name)
                                    == Some(std::ffi::OsStr::new(&local_directory))
                                    || session_cwd(&session).is_some_and(|cwd| {
                                        path_is_within(&cwd, &context.project_root)
                                    })
                            })
                },
            )?;
        }
        Ok(discovery)
    }

    pub fn destination(&self, context: &SyncContext, resource: &RemoteResource) -> Result<PathBuf> {
        validate_relative_path(&resource.path)?;
        match (context.scope, resource.kind) {
            (Scope::Global, ResourceKind::Skills)
                if resource.path.starts_with("skills/")
                    && !is_managed_skill_path(&resource.path) =>
            {
                Ok(self.home.join(&resource.path))
            }
            (Scope::Project, ResourceKind::Skills)
                if resource.path.starts_with(".claude/skills/") =>
            {
                Ok(context.project_root.join(&resource.path))
            }
            (Scope::Project, ResourceKind::Memory) => {
                let relative = resource
                    .path
                    .strip_prefix("memory/")
                    .filter(|rest| !rest.split('/').any(|part| part.starts_with('.')))
                    .context("invalid memory path")?;
                Ok(self
                    .memory_directory(&context.project_root)
                    .context("this checkout has no memory folder yet")?
                    .join(relative))
            }
            (scope, ResourceKind::Histories) => {
                let relative = resource
                    .path
                    .strip_prefix("claude/")
                    .context("invalid Claude history path")?;
                if scope == Scope::Global && relative == "history.jsonl" {
                    return Ok(self.home.join(relative));
                }
                let (directory, rest) = relative
                    .strip_prefix("projects/")
                    .and_then(|path| path.split_once('/'))
                    .filter(|(_, rest)| valid_session_path(rest))
                    .context("invalid Claude history path")?;
                Ok(self.session_destination(directory, rest))
            }
            _ => bail!("invalid Claude resource path"),
        }
    }

    fn desired_modified_at(resource: &RemoteResource) -> Option<SystemTime> {
        resource.modified_at.or_else(|| {
            (resource.kind == ResourceKind::Histories)
                .then(|| latest_history_timestamp(&resource.content))
                .flatten()
        })
    }

    pub fn write(&self, context: &SyncContext, resource: &RemoteResource) -> Result<WriteOutcome> {
        let root = match (context.scope, resource.kind) {
            (Scope::Project, ResourceKind::Skills) => &context.project_root,
            _ => &self.home,
        };
        let destination = self.destination(context, resource)?;
        reject_symlink_ancestors(root, &destination)?;
        write_file(&destination, resource, Self::desired_modified_at(resource))
    }

    /// A restored transcript can retain the working directory of its source device.
    /// Inspect its native destination even if project discovery skipped that directory.
    pub fn existing_history(
        &self,
        context: &SyncContext,
        resource: &RemoteResource,
    ) -> Result<Option<LocalResource>> {
        let path = self.destination(context, resource)?;
        reject_symlink_ancestors(&self.home, &path)?;
        match fs::metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let mut found = Discovery::default();
        collect_file(&path, resource.path.clone(), resource.kind, &mut found)?;
        if let Some(warning) = found.warnings.first() {
            bail!("{warning}");
        }
        Ok(found.resources.pop())
    }
}

const MAX_DIRECTORY_NAME: usize = 200;
const COMPANION_DIRECTORIES: [&str; 2] = ["subagents", "tool-results"];

/// Encode a working directory the way Claude Code names `projects/` entries.
pub(crate) fn project_directory_name(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .flat_map(|character| {
            let count = if character.is_ascii_alphanumeric() {
                0
            } else {
                character.len_utf16()
            };
            std::iter::repeat_n('-', count)
                .chain(character.is_ascii_alphanumeric().then_some(character))
        })
        .collect()
}

/// Global skill folders that Claude Code manages itself: `.system` holds bundled
/// skills, `synced` mirrors the account's claude.ai skills on every start and
/// `.trash` keeps the ones it removed.
fn is_managed_skill_directory(name: impl AsRef<std::ffi::OsStr>) -> bool {
    matches!(
        name.as_ref().to_str(),
        Some(".system" | "synced" | ".trash")
    )
}

/// Whether an archived global skill path lies in a folder that is not synced.
/// Earlier versions uploaded some of them.
pub(crate) fn is_managed_skill_path(path: &str) -> bool {
    path.strip_prefix("skills/")
        .and_then(|rest| rest.split('/').next())
        .is_some_and(is_managed_skill_directory)
}

pub(crate) fn is_session_id(name: &str) -> bool {
    name.len() == 36
        && name
            .chars()
            .all(|character| character.is_ascii_hexdigit() || character == '-')
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
}

fn is_companion_directory(name: &std::ffi::OsStr) -> bool {
    COMPANION_DIRECTORIES
        .iter()
        .any(|directory| name == *directory)
}

/// Accept `<session>.jsonl` and files in `<session>/subagents` or `<session>/tool-results`.
fn valid_session_path(rest: &str) -> bool {
    let parts = rest.split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        [file] => is_jsonl(Path::new(file)),
        [session, directory, file] => {
            is_session_id(session) && COMPANION_DIRECTORIES.contains(directory) && !file.is_empty()
        }
        _ => false,
    }
}

/// Return the main transcript that owns a discovered transcript or companion file.
fn session_file(projects: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(projects).ok()?;
    let rest =
        crate::agent::archive_path(relative.components().skip(1).collect::<PathBuf>().as_path())
            .ok()?;
    if !valid_session_path(&rest) {
        return None;
    }
    let directory = projects.join(relative.components().next()?);
    Some(match rest.split_once('/') {
        Some((session, _)) => directory.join(format!("{session}.jsonl")),
        None => path.to_path_buf(),
    })
}

pub(crate) fn is_jsonl(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Visibility, sha256};

    const SESSION: &str = "0b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a21";

    fn remote(path: &str, content: &[u8]) -> RemoteResource {
        RemoteResource {
            kind: ResourceKind::Histories,
            path: path.to_owned(),
            content: content.to_vec(),
            sha256: sha256(content),
            visibility: Visibility::Private,
            author_email: "author@example.com".to_owned(),
            sync_version: 1,
            size: 0,
            modified_at: None,
        }
    }

    fn project(root: &Path) -> SyncContext {
        SyncContext {
            scope: Scope::Project,
            project_root: root.to_path_buf(),
            project_key: "git-test".to_owned(),
        }
    }

    #[test]
    fn claude_managed_skill_folders_are_not_synced() {
        let temporary = tempfile::tempdir().unwrap();
        let adapter = ClaudeAdapter {
            home: temporary.path().join("claude"),
            placements: RefCell::default(),
        };
        for path in [
            "skills/mine/SKILL.md",
            "skills/mine/synced/notes.md",
            "skills/synced/bucket/pdf/SKILL.md",
            "skills/.system/bundled/SKILL.md",
            "skills/.trash/removed/old/SKILL.md",
        ] {
            let file = adapter.home.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "skill").unwrap();
        }
        let global = SyncContext {
            scope: Scope::Global,
            ..project(temporary.path())
        };

        let mut paths = adapter
            .discover(&global, ResourceSelection::Skills)
            .unwrap()
            .resources
            .into_iter()
            .map(|resource| resource.path)
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(
            paths,
            ["skills/mine/SKILL.md", "skills/mine/synced/notes.md"]
        );

        let skill = |path: &str| RemoteResource {
            kind: ResourceKind::Skills,
            ..remote(path, b"skill")
        };
        assert!(
            adapter
                .destination(&global, &skill("skills/synced/bucket/pdf/SKILL.md"))
                .is_err()
        );
        assert!(
            adapter
                .destination(&global, &skill("skills/mine/synced/notes.md"))
                .is_ok()
        );
    }

    #[test]
    fn directory_names_match_claude_code_encoding() {
        assert_eq!(
            project_directory_name(Path::new("/home/me/Projects/agent.sync")),
            "-home-me-Projects-agent-sync"
        );
        assert_eq!(
            project_directory_name(Path::new(r"C:\Users\me\app")),
            "C--Users-me-app"
        );
    }

    #[test]
    fn transcripts_from_another_checkout_restore_into_the_local_project_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let checkout = temporary.path().join("work/app");
        fs::create_dir_all(&checkout).unwrap();
        let adapter = ClaudeAdapter {
            home: temporary.path().join("claude"),
            placements: RefCell::default(),
        };
        let context = project(&checkout);
        adapter.place_sessions(HashMap::from([(SESSION.to_owned(), checkout.clone())]));
        // A leftover folder of the other device must not capture the session.
        fs::create_dir_all(adapter.home.join("projects/-Users-other-code-app/memory")).unwrap();
        let local = project_directory_name(&checkout);
        let foreign = "-Users-other-code-app";
        let session = format!("claude/projects/{foreign}/{SESSION}.jsonl");
        let companion = format!("claude/projects/{foreign}/{SESSION}/tool-results/a.txt");
        let subagent = format!("claude/projects/{foreign}/{SESSION}/subagents/agent-1.jsonl");
        let line = serde_json::json!({"type": "user", "sessionId": SESSION, "cwd": "/Users/other/code/app",
            "message": {"content": "hello"}})
        .to_string();
        for (path, content) in [
            (&session, line.as_bytes()),
            (&companion, b"tool output".as_slice()),
            (&subagent, line.as_bytes()),
        ] {
            adapter.write(&context, &remote(path, content)).unwrap();
        }
        let directory = adapter.home.join("projects").join(&local);
        assert!(directory.join(format!("{SESSION}.jsonl")).is_file());
        assert!(directory.join(SESSION).join("tool-results/a.txt").is_file());
        assert!(
            !adapter
                .home
                .join("projects")
                .join(foreign)
                .join(format!("{SESSION}.jsonl"))
                .exists()
        );

        // The global pass reuses the remapped directory instead of creating a copy.
        let global = SyncContext {
            scope: Scope::Global,
            ..context.clone()
        };
        assert_eq!(
            adapter
                .destination(&global, &remote(&session, b""))
                .unwrap(),
            directory.join(format!("{SESSION}.jsonl"))
        );
        let existing = adapter
            .existing_history(&context, &remote(&companion, b""))
            .unwrap()
            .unwrap();
        assert_eq!(existing.path, companion);

        // Project discovery owns files in its directory even with a foreign cwd.
        let found = adapter
            .discover(&context, ResourceSelection::Histories)
            .unwrap()
            .resources;
        let mut paths = found.iter().map(|r| r.path.as_str()).collect::<Vec<_>>();
        paths.sort();
        assert_eq!(
            paths,
            [
                format!("claude/projects/{local}/{SESSION}.jsonl"),
                format!("claude/projects/{local}/{SESSION}/subagents/agent-1.jsonl"),
                format!("claude/projects/{local}/{SESSION}/tool-results/a.txt"),
            ]
        );
    }

    #[test]
    fn sessions_without_a_local_checkout_keep_their_original_folder() {
        let temporary = tempfile::tempdir().unwrap();
        let checkout = temporary.path().join("app");
        let adapter = ClaudeAdapter {
            home: temporary.path().join("claude"),
            placements: RefCell::default(),
        };
        let original = adapter.home.join("projects/original");
        fs::create_dir_all(original.join("memory")).unwrap();
        fs::create_dir_all(&checkout).unwrap();
        fs::write(original.join("memory/MEMORY.md"), "notes").unwrap();
        let path = format!("claude/projects/original/{SESSION}.jsonl");
        assert_eq!(
            adapter
                .destination(&project(&checkout), &remote(&path, b""))
                .unwrap(),
            original.join(format!("{SESSION}.jsonl"))
        );
        for invalid in [
            "claude/projects/original/memory/MEMORY.md",
            "claude/projects/original/not-a-session/subagents/a.jsonl",
            "claude/projects/../escape.jsonl",
        ] {
            assert!(
                adapter
                    .destination(&project(&checkout), &remote(invalid, b""))
                    .is_err(),
                "{invalid}"
            );
        }
        let global = SyncContext {
            scope: Scope::Global,
            ..project(&checkout)
        };
        assert!(
            adapter
                .discover(&global, ResourceSelection::Histories)
                .unwrap()
                .resources
                .is_empty()
        );
    }
}
