//! The files on this device that take part in a sync.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

use crate::{
    agent::{
        ClaudeAdapter, ConfigurationAdapter, INSTRUCTION_PATHSPECS, InstructionsAdapter,
        WriteOutcome, reject_symlink_ancestors,
    },
    config::config_path,
    history::{SessionSummary, discover_sessions},
    model::{
        LocalResource, RemoteResource, ResourceKind, ResourceSelection, Scope, SyncContext,
        session_id, sha256,
    },
    project,
};

/// A known checkout and the project it belongs to.
pub(crate) struct Checkout {
    pub context: SyncContext,
    /// The same project at its main checkout, which differs for a linked worktree.
    pub main: SyncContext,
}

pub(crate) struct Workspace {
    pub claude: ClaudeAdapter,
    instructions: InstructionsAdapter,
    pub configuration: ConfigurationAdapter,
    /// Files Git tracks in each project, read once per operation.
    tracked: RefCell<HashMap<PathBuf, BTreeSet<String>>>,
}

impl Workspace {
    pub fn new() -> Result<Self> {
        let claude = ClaudeAdapter::new()?;
        Ok(Self {
            instructions: InstructionsAdapter::new(claude.home().to_owned()),
            configuration: ConfigurationAdapter::new(claude.home().to_owned()),
            claude,
            tracked: RefCell::default(),
        })
    }

    pub fn global(&self) -> SyncContext {
        SyncContext {
            scope: Scope::Global,
            project_root: self.claude.home().to_path_buf(),
            project_key: String::new(),
        }
    }

    /// Git already carries tracked project files between devices. Syncing them
    /// as well would replace one branch's version with another's.
    pub fn tracked_by_git(&self, context: &SyncContext, kind: ResourceKind, path: &str) -> bool {
        if context.scope == Scope::Global
            || !matches!(kind, ResourceKind::Skills | ResourceKind::Instructions)
        {
            return false;
        }
        self.tracked
            .borrow_mut()
            .entry(context.project_root.clone())
            .or_insert_with_key(|root| {
                let mut pathspecs = INSTRUCTION_PATHSPECS.to_vec();
                pathspecs.push(".claude/skills");
                project::tracked_files(root, &pathspecs)
            })
            .contains(path)
    }

    pub fn roots(&self) -> Result<BTreeSet<PathBuf>> {
        Ok(BTreeSet::from_iter(self.claude.known_project_roots()?))
    }

    pub fn checkouts(&self) -> Result<Vec<Checkout>> {
        self.roots()?
            .iter()
            .map(|root| {
                let context = project::context(Scope::Project, Some(root), None)?;
                let main = match project::main_checkout(root) {
                    main if main == *root => context.clone(),
                    main => project::context(Scope::Project, Some(&main), None)?,
                };
                Ok(Checkout { context, main })
            })
            .collect()
    }

    /// The projects whose memory syncs. Worktrees share the memory of their main
    /// checkout. Without a Git remote only the folder name identifies a project,
    /// so two folders of the same name are left alone.
    pub fn memory_contexts(&self, checkouts: &[Checkout]) -> Vec<SyncContext> {
        let projects: BTreeMap<_, _> = checkouts
            .iter()
            .map(|checkout| (&checkout.main.project_root, &checkout.main))
            .collect();
        let mut named = HashMap::<_, usize>::new();
        for context in projects.values() {
            *named.entry(&context.project_key).or_default() += 1;
        }
        projects
            .into_values()
            .filter(|context| {
                context.project_key.starts_with("git-") || named[&context.project_key] == 1
            })
            .filter(|context| self.claude.uses_memory_directory(&context.project_root))
            .cloned()
            .collect()
    }

    pub fn sessions_root(&self) -> PathBuf {
        self.claude.home().join("projects")
    }

    pub fn sessions(&self) -> Result<Vec<SessionSummary>> {
        discover_sessions(&self.sessions_root())
    }

    pub fn project_sessions<'a>(
        &self,
        context: &SyncContext,
        sessions: &'a [SessionSummary],
    ) -> Result<Vec<&'a SessionSummary>> {
        let indexed = read_project_sessions(&context.project_key)?;
        let root = self.sessions_root();
        Ok(sessions
            .iter()
            .filter(|session| {
                if path_belongs_to(&session.project_path, &context.project_root) {
                    return true;
                }
                Path::new(&session.path)
                    .strip_prefix(&root)
                    .ok()
                    .and_then(|relative| {
                        crate::agent::archive_path(&Path::new("claude/projects").join(relative))
                            .ok()
                    })
                    .is_some_and(|path| indexed.contains(&history_key(&path)))
            })
            .collect())
    }

    pub fn discover(
        &self,
        context: &SyncContext,
        selection: ResourceSelection,
    ) -> Result<Vec<LocalResource>> {
        let mut discovery = self.claude.discover(context, selection)?;
        if selection.includes(ResourceKind::Instructions) {
            self.instructions.discover(context, &mut discovery)?;
        }
        if selection.includes(ResourceKind::Config) {
            self.configuration.discover(context, &mut discovery)?;
        }
        discovery
            .resources
            .retain(|resource| !self.tracked_by_git(context, resource.kind, &resource.path));
        Ok(discovery.resources)
    }

    /// Where an archived file belongs on this device.
    pub fn destination(&self, context: &SyncContext, resource: &RemoteResource) -> Result<PathBuf> {
        match resource.kind {
            ResourceKind::Instructions => self.instructions.destination(context, resource),
            ResourceKind::Config => self.configuration.destination(context, resource),
            _ => self.claude.destination(context, resource),
        }
    }

    /// Whether a sync leaves this device's copy alone: it is behind a symbolic
    /// link, which is the user's own way to share it, or it cannot be read.
    pub fn is_out_of_reach(&self, context: &SyncContext, resource: &RemoteResource) -> bool {
        let Ok(destination) = self.destination(context, resource) else {
            return false;
        };
        let home = self.claude.home();
        let root = match destination.starts_with(home) {
            true => home,
            false => &context.project_root,
        };
        reject_symlink_ancestors(root, &destination).is_err()
            || resource.kind == ResourceKind::Config
                && self.configuration.is_unreadable(&resource.path)
    }

    pub fn write(&self, context: &SyncContext, resource: &RemoteResource) -> Result<WriteOutcome> {
        match resource.kind {
            ResourceKind::Instructions => self.instructions.write(context, resource),
            ResourceKind::Config => self.configuration.write(context, resource),
            _ => self.claude.write(context, resource),
        }
    }
}

/// Claude stores transcripts under an encoded working directory that differs
/// between devices. Match them by session file instead of by that directory.
pub(crate) fn history_key(path: &str) -> String {
    match path
        .strip_prefix("claude/projects/")
        .and_then(|rest| rest.split_once('/'))
    {
        Some((_, session)) => format!("claude/projects/*/{session}"),
        None => path.to_owned(),
    }
}

fn project_sessions_path(project_key: &str) -> Result<PathBuf> {
    Ok(project_sessions_directory()?.join(format!("{}.json", sha256(project_key.as_bytes()))))
}

fn project_sessions_directory() -> Result<PathBuf> {
    Ok(config_path()?.with_file_name("project-sessions"))
}

/// Whether a sync ran here before files were compared with their last shared copy.
pub(crate) fn synced_by_an_earlier_version() -> bool {
    project_sessions_directory().is_ok_and(|directory| directory.is_dir())
}

pub(crate) fn read_project_sessions(project_key: &str) -> Result<BTreeSet<String>> {
    let path = project_sessions_path(project_key)?;
    match fs::read(&path) {
        Ok(content) => serde_json::from_slice::<BTreeSet<String>>(&content)
            .map(|paths| paths.iter().map(|path| history_key(path)).collect())
            .with_context(|| format!("could not parse {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

/// The sessions this device matched to a project in earlier syncs.
pub(crate) fn indexed_sessions(project_key: &str) -> Result<Vec<String>> {
    Ok(read_project_sessions(project_key)?
        .iter()
        .filter_map(|path| session_id(path).map(str::to_owned))
        .collect())
}

pub(crate) fn save_project_sessions(project_key: &str, paths: BTreeSet<String>) -> Result<()> {
    let mut indexed = read_project_sessions(project_key)?;
    let previous_count = indexed.len();
    indexed.extend(paths.iter().map(|path| history_key(path)));
    if indexed.len() == previous_count {
        return Ok(());
    }
    let path = project_sessions_path(project_key)?;
    let parent = path
        .parent()
        .context("project sessions index has no parent")?;
    crate::operation::before_write(&path)?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&serde_json::to_vec(&indexed)?)?;
    temporary
        .persist(&path)
        .with_context(|| format!("could not replace {}", path.display()))?;
    Ok(())
}

fn path_belongs_to(candidate: &str, root: &Path) -> bool {
    if candidate.is_empty() {
        return false;
    }
    let candidate =
        project::canonicalize(Path::new(candidate)).unwrap_or_else(|_| PathBuf::from(candidate));
    let root = project::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    candidate.starts_with(root)
}
