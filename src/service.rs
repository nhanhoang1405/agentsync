//! Application services shared by the terminal UI and CLI.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    agent::{
        ClaudeAdapter, INSTRUCTION_PATHSPECS, InstructionsAdapter, WriteOutcome,
        is_managed_skill_path,
    },
    config::{Config, config_path, open_lock},
    db::{CodexData, Database, ListFilter},
    history::{
        ChatSession, SessionSummary, clear_session_cache, discover_sessions, read_session,
        validated_session_path,
    },
    merge,
    model::{
        LocalResource, RemoteResource, ResourceKind, ResourceSelection, ResourceSummary, Rows,
        Scope, SyncContext, Visibility, session_id, sha256, skill_name, skill_path_parts,
        system_times_match,
    },
    project, schedule, sessions,
};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectView {
    pub key: String,
    pub name: String,
    pub path: String,
    pub session_count: usize,
    pub latest_session_at: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillView {
    pub id: String,
    pub name: String,
    pub scope: Scope,
    pub project_key: String,
    pub project_path: Option<String>,
    pub files: Vec<SkillFileView>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillFileView {
    pub path: String,
    pub title: String,
    pub content: String,
}

/// The instruction files of one scope: the global file or one project's files.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionSetView {
    pub id: String,
    pub name: String,
    pub scope: Scope,
    pub project_key: String,
    /// The local checkout, when this device has one.
    pub project_path: Option<String>,
    /// The archive author; `None` for local files.
    pub author_email: Option<String>,
    pub visibility: Visibility,
    pub sync_version: i64,
    pub files: Vec<SkillFileView>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSkillView {
    pub id: String,
    pub name: String,
    pub scope: Scope,
    pub project_key: String,
    pub author_email: String,
    pub visibility: Visibility,
    pub sync_version: i64,
    pub files: Vec<SkillFileView>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushRequest {
    pub scope: Scope,
    pub project_root: Option<String>,
    pub project_key: Option<String>,
    pub resource: String,
    pub skill_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    pub scope: Scope,
    pub project_root: Option<String>,
    pub project_key: Option<String>,
    pub resource: String,
    pub author: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    pub skill_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySyncRequest {
    pub project_root: String,
    pub project_key: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResult {
    pub uploaded: usize,
    pub written: usize,
    pub metadata_updated: usize,
    pub conflicts: usize,
    pub unchanged: usize,
    /// Sessions moved into the folder `claude --resume` reads for their checkout.
    pub relocated: usize,
    /// Sessions removed after 30 days without activity.
    pub expired: usize,
    pub resources: Vec<ResourceSummary>,
}

pub const ARCHIVED_SESSIONS: &str = "";

/// The prompt history every session on a device appends to.
const PROMPT_HISTORY: &str = "claude/history.jsonl";

struct Workspace {
    claude: ClaudeAdapter,
    instructions: InstructionsAdapter,
    /// Files Git tracks in each project, read once per operation.
    tracked: RefCell<HashMap<PathBuf, BTreeSet<String>>>,
}

impl Workspace {
    fn new() -> Result<Self> {
        let claude = ClaudeAdapter::new()?;
        Ok(Self {
            instructions: InstructionsAdapter::new(claude.home().to_owned()),
            claude,
            tracked: RefCell::default(),
        })
    }

    /// Git already carries tracked project files between devices. Syncing them
    /// as well would replace one branch's version with another's.
    fn tracked_by_git(&self, context: &SyncContext, kind: ResourceKind, path: &str) -> bool {
        if context.scope == Scope::Global || kind == ResourceKind::Histories {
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

    fn roots(&self) -> Result<BTreeSet<PathBuf>> {
        Ok(BTreeSet::from_iter(self.claude.known_project_roots()?))
    }

    fn sessions_root(&self) -> PathBuf {
        self.claude.home().join("projects")
    }

    fn sessions(&self) -> Result<Vec<SessionSummary>> {
        discover_sessions(&self.sessions_root())
    }

    fn project_sessions<'a>(
        &self,
        context: &SyncContext,
        sessions: &'a [SessionSummary],
    ) -> Result<Vec<&'a SessionSummary>> {
        let indexed = read_project_sessions(context)?;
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

    fn discover(
        &self,
        context: &SyncContext,
        selection: ResourceSelection,
    ) -> Result<Vec<LocalResource>> {
        let mut discovery = self.claude.discover(context, selection)?;
        if selection.includes(ResourceKind::Instructions) {
            self.instructions.discover(context, &mut discovery)?;
        }
        discovery
            .resources
            .retain(|resource| !self.tracked_by_git(context, resource.kind, &resource.path));
        Ok(discovery.resources)
    }

    fn write(
        &self,
        context: &SyncContext,
        resource: &RemoteResource,
        result: &mut SyncResult,
    ) -> Result<()> {
        result.record(match resource.kind {
            ResourceKind::Instructions => self.instructions.write(context, resource)?,
            ResourceKind::Skills | ResourceKind::Histories => {
                self.claude.write(context, resource)?
            }
        });
        Ok(())
    }
}

/// Session housekeeping decided inside a sync transaction and applied to local
/// files once it commits, so a cancelled sync leaves them alone.
struct SessionPlan {
    checkouts: Vec<sessions::Checkout>,
    placements: HashMap<String, PathBuf>,
    expired: BTreeSet<String>,
    now: SystemTime,
}

impl SessionPlan {
    /// Expire idle sessions in the archive and choose where the others belong.
    fn prepare(workspace: &Workspace, config: &Config, database: &mut Database) -> Result<Self> {
        let now = SystemTime::now();
        let files = database.session_files(&config.email)?;
        let local = sessions::local_sessions(&workspace.sessions_root())?;
        let expired = sessions::expired(&files, &local, now);
        if !expired.is_empty() {
            database.remove_sessions(&config.email, &expired, now)?;
        }
        let names = database
            .projects(&config.email)?
            .into_iter()
            .filter(|(author, ..)| *author == config.email)
            .map(|(_, key, name, _, _)| (key, name))
            .collect();
        let checkouts = sessions::checkouts(&workspace.roots()?)?;
        let placements = sessions::placements(&files, &names, &checkouts);
        workspace.claude.place_sessions(placements.clone());
        Ok(Self {
            checkouts,
            placements,
            expired,
            now,
        })
    }

    fn apply(&self, workspace: &Workspace, result: &mut SyncResult) -> Result<()> {
        let projects = workspace.sessions_root();
        sessions::delete_expired(&projects, &self.expired, self.now)?;
        result.expired = self.expired.len();
        result.relocated =
            sessions::relocate(&projects, &self.placements, &self.checkouts, |root| {
                workspace.claude.local_project_directory(root)
            })?;
        if result.expired > 0 || result.relocated > 0 {
            clear_session_cache();
        }
        Ok(())
    }
}

impl SyncResult {
    fn record(&mut self, outcome: WriteOutcome) {
        match outcome {
            WriteOutcome::Created | WriteOutcome::Updated => self.written += 1,
            WriteOutcome::MetadataUpdated => self.metadata_updated += 1,
            WriteOutcome::Unchanged => self.unchanged += 1,
        }
    }

    fn add(&mut self, result: Self) {
        self.uploaded += result.uploaded;
        self.written += result.written;
        self.metadata_updated += result.metadata_updated;
        self.conflicts += result.conflicts;
        self.unchanged += result.unchanged;
        self.relocated += result.relocated;
        self.expired += result.expired;
        self.resources.extend(result.resources);
    }
}

pub fn list_projects() -> Result<Vec<ProjectView>> {
    let workspace = Workspace::new()?;
    let sessions = workspace.sessions()?;
    let roots = workspace.roots()?;
    let mut projects = Vec::new();
    let mut assigned = BTreeSet::new();
    for root in roots {
        let context = project::context(Scope::Project, Some(&root), None)?;
        let matching = workspace.project_sessions(&context, &sessions)?;
        assigned.extend(matching.iter().map(|session| session.path.as_str()));
        projects.push(project_view(context, &matching));
    }
    projects.sort_by(|left, right| {
        right
            .latest_session_at
            .cmp(&left.latest_session_at)
            .then_with(|| left.name.cmp(&right.name))
    });
    let archived = sessions
        .iter()
        .filter(|session| !assigned.contains(session.path.as_str()))
        .collect::<Vec<_>>();
    if !archived.is_empty() {
        projects.push(ProjectView {
            key: String::new(),
            name: "Archived sessions".into(),
            path: ARCHIVED_SESSIONS.into(),
            session_count: archived.len(),
            latest_session_at: archived
                .iter()
                .filter_map(|session| session.started_at.clone())
                .max(),
        });
    }
    Ok(projects)
}

#[derive(Clone)]
pub struct HistoryProject {
    pub key: String,
    pub name: String,
    pub sessions: usize,
    pub visibility: Visibility,
    /// Set only for projects shared by another author.
    pub shared_by: Option<String>,
}

pub fn local_projects() -> Result<Vec<HistoryProject>> {
    let workspace = Workspace::new()?;
    let sessions = workspace.sessions()?;
    let mut groups = BTreeMap::new();
    for root in workspace.roots()? {
        let context = project::context(Scope::Project, Some(&root), None)?;
        let matching = workspace.project_sessions(&context, &sessions)?;
        let name = root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let (_, paths) = groups
            .entry(context.project_key)
            .or_insert_with(|| (name, BTreeSet::new()));
        paths.extend(matching.into_iter().map(|session| &session.path));
    }
    let mut projects: Vec<_> = groups
        .into_iter()
        .map(|(key, (name, paths))| HistoryProject {
            key,
            name,
            sessions: paths.len(),
            visibility: Visibility::Private,
            shared_by: None,
        })
        .collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(projects)
}

pub fn remote_projects(config: &Config) -> Result<Vec<HistoryProject>> {
    let (config, mut db) = connected_database(config)?;
    db.projects(&config.email)?
        .into_iter()
        .map(|(author, key, name, visibility, count)| {
            Ok(HistoryProject {
                key,
                name,
                sessions: usize::try_from(count)?,
                visibility: crate::model::parse_visibility(&visibility)?,
                shared_by: (author != config.email).then_some(author),
            })
        })
        .collect()
}

pub fn set_project_visibility(
    config: &Config,
    project: &HistoryProject,
    visibility: Visibility,
) -> Result<()> {
    if project.shared_by.is_some() {
        bail!("Only the project owner can change visibility");
    }
    let (config, mut db) = connected_database(config)?;
    db.transaction(|db| {
        db.record_project(&config.email, &project.key, &project.name)?;
        db.set_project_public(
            &config.email,
            &project.key,
            visibility == Visibility::Public,
        )
    })
}

/// Remove one of the user's skills from the archive. Local copies stay; sync
/// skips them until one of their files is edited after the removal.
pub fn remove_remote_skill(config: &Config, skill: &RemoteSkillView) -> Result<usize> {
    let _lock = sync_lock()?;
    let (config, mut db) = connected_database(config)?;
    if skill.author_email != config.email {
        bail!("Only the author can remove a skill from the archive");
    }
    db.transaction(|db| {
        db.remove_skill(
            &config.email,
            skill.scope,
            &skill.project_key,
            &skill.name,
            SystemTime::now(),
        )
    })
}

/// Remove one of the user's projects and its sessions from the archive.
/// Local transcripts stay; sync skips them until they change again.
pub fn remove_remote_project(config: &Config, project: &HistoryProject) -> Result<usize> {
    if project.shared_by.is_some() {
        bail!("Only the project owner can remove its sessions");
    }
    let _lock = sync_lock()?;
    let (config, mut db) = connected_database(config)?;
    db.transaction(|db| db.remove_project_sessions(&config.email, &project.key, SystemTime::now()))
}

pub fn list_skills() -> Result<Vec<SkillView>> {
    let workspace = Workspace::new()?;
    let mut skills = BTreeMap::new();
    collect_skills(
        &workspace,
        global_context(workspace.claude.home()),
        &mut skills,
    )?;
    for root in workspace.roots()? {
        let context = project::context(Scope::Project, Some(&root), None)?;
        collect_skills(&workspace, context, &mut skills)?;
    }
    Ok(skills.into_values().collect())
}

pub fn list_remote_skills(config: &Config) -> Result<Vec<RemoteSkillView>> {
    let (config, mut database) = connected_database(config)?;
    let stored = database.skills(&config.email)?;
    let mut skills = BTreeMap::new();

    let mut latest = BTreeMap::new();
    for item in stored {
        let resource = &item.resource;
        let key = (
            resource.author_email.clone(),
            item.scope.as_str(),
            item.project_key.clone(),
            resource.path.clone(),
        );
        let rank = (resource.modified_at, resource.sync_version);
        latest
            .entry(key)
            .and_modify(|current: &mut crate::model::StoredResource| {
                if rank > (current.resource.modified_at, current.resource.sync_version) {
                    *current = item.clone();
                }
            })
            .or_insert(item);
    }
    for stored_resource in latest.into_values() {
        let resource = stored_resource.resource;
        verify_remote(&resource)?;
        let Some((name, relative)) = skill_path_parts(&resource.path) else {
            continue;
        };
        if !visible_skill_file(relative) {
            continue;
        }
        let name = name.to_owned();
        let relative = relative.to_owned();
        let Ok(content) = String::from_utf8(resource.content) else {
            continue;
        };
        let key = format!(
            "{}:{}:{}:{}",
            resource.author_email, stored_resource.scope, stored_resource.project_key, name
        );
        let skill = skills
            .entry(key.clone())
            .or_insert_with(|| RemoteSkillView {
                id: key,
                name,
                scope: stored_resource.scope,
                project_key: stored_resource.project_key,
                author_email: resource.author_email,
                visibility: resource.visibility,
                sync_version: resource.sync_version,
                files: Vec::new(),
            });
        skill.sync_version = skill.sync_version.max(resource.sync_version);
        skill.files.push(SkillFileView {
            path: resource.path,
            title: relative.clone(),
            content,
        });
    }
    for skill in skills.values_mut() {
        sort_skill_files(&mut skill.files);
    }
    Ok(skills.into_values().collect())
}

/// Local instruction files: the global file, then each known project's files.
pub fn list_instructions() -> Result<Vec<InstructionSetView>> {
    let workspace = Workspace::new()?;
    let mut sets = Vec::new();
    let global = global_context(workspace.claude.home());
    let mut contexts = vec![global];
    for root in workspace.roots()? {
        contexts.push(project::context(Scope::Project, Some(&root), None)?);
    }
    for context in contexts {
        let files = workspace
            .discover(&context, ResourceSelection::Instructions)?
            .into_iter()
            .filter_map(|resource| {
                let content = String::from_utf8(resource.content).ok()?;
                Some(SkillFileView {
                    title: resource.path.clone(),
                    path: resource.path,
                    content,
                })
            })
            .collect::<Vec<_>>();
        if files.is_empty() {
            continue;
        }
        let project = context.scope == Scope::Project;
        sets.push(InstructionSetView {
            id: format!("{}:{}", context.scope, context.project_root.display()),
            name: instruction_set_name(&context),
            scope: context.scope,
            project_key: context.project_key.clone(),
            project_path: project.then(|| context.project_root.display().to_string()),
            author_email: None,
            visibility: Visibility::Private,
            sync_version: 0,
            files: sorted_instruction_files(files),
        });
    }
    Ok(sets)
}

/// Archived instruction files grouped by author and scope. Projects are named
/// after a local checkout or the name recorded with their sessions.
pub fn list_remote_instructions(config: &Config) -> Result<Vec<InstructionSetView>> {
    let workspace = Workspace::new()?;
    let (config, mut database) = connected_database(config)?;
    let mut names = BTreeMap::new();
    for (_, key, name, _, _) in database.projects(&config.email)? {
        names.entry(key).or_insert(name);
    }
    for root in workspace.roots()? {
        let context = project::context(Scope::Project, Some(&root), None)?;
        names.insert(context.project_key.clone(), instruction_set_name(&context));
    }
    let mut sets = BTreeMap::new();
    for stored in database.instructions(&config.email)? {
        let resource = stored.resource;
        verify_remote(&resource)?;
        let Ok(content) = String::from_utf8(resource.content) else {
            continue;
        };
        let key = format!(
            "{}:{}:{}",
            resource.author_email, stored.scope, stored.project_key
        );
        let name = match stored.scope {
            Scope::Global => "Global".to_owned(),
            Scope::Project => names.get(&stored.project_key).cloned().unwrap_or_else(|| {
                format!(
                    "project {}",
                    stored.project_key.chars().take(12).collect::<String>()
                )
            }),
        };
        let set = sets
            .entry(key.clone())
            .or_insert_with(|| InstructionSetView {
                id: key,
                name,
                scope: stored.scope,
                project_key: stored.project_key,
                project_path: None,
                author_email: Some(resource.author_email),
                visibility: resource.visibility,
                sync_version: resource.sync_version,
                files: Vec::new(),
            });
        set.sync_version = set.sync_version.max(resource.sync_version);
        set.files.push(SkillFileView {
            title: resource.path.clone(),
            path: resource.path,
            content,
        });
    }
    Ok(sets
        .into_values()
        .map(|mut set| {
            set.files = sorted_instruction_files(set.files);
            set
        })
        .collect())
}

/// Remove the user's archived instruction files for one scope. Local files
/// stay; sync skips them until they are edited after the removal.
pub fn remove_remote_instructions(config: &Config, set: &InstructionSetView) -> Result<usize> {
    let _lock = sync_lock()?;
    let (config, mut db) = connected_database(config)?;
    if set.author_email.as_deref() != Some(config.email.as_str()) {
        bail!("Only the author can remove these instructions from the archive");
    }
    db.transaction(|db| {
        db.remove_instructions(
            &config.email,
            set.scope,
            &set.project_key,
            SystemTime::now(),
        )
    })
}

/// What the archive still holds from the time AgentSync also synced Codex.
pub fn codex_data(config: &Config) -> Result<CodexData> {
    let (config, mut database) = connected_database(config)?;
    database.codex_data(&config.email)
}

/// Permanently delete it. Returns the number of files deleted.
pub fn remove_codex_data(config: &Config) -> Result<u64> {
    let _lock = sync_lock()?;
    let (config, mut database) = connected_database(config)?;
    database.remove_codex_data(&config.email)
}

fn instruction_set_name(context: &SyncContext) -> String {
    match context.scope {
        Scope::Global => "Global".into(),
        Scope::Project => context
            .project_root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
    }
}

/// Root file first, then nested files by path.
fn sorted_instruction_files(mut files: Vec<SkillFileView>) -> Vec<SkillFileView> {
    files.sort_by(|left, right| {
        (left.path.contains('/'), &left.path).cmp(&(right.path.contains('/'), &right.path))
    });
    files
}

pub fn list_sessions(project_path: &str) -> Result<Vec<SessionSummary>> {
    let workspace = Workspace::new()?;
    let sessions = workspace.sessions()?;
    if project_path != ARCHIVED_SESSIONS {
        let context = project::context(Scope::Project, Some(Path::new(project_path)), None)?;
        return Ok(workspace
            .project_sessions(&context, &sessions)?
            .into_iter()
            .cloned()
            .collect());
    }
    let mut assigned = BTreeSet::new();
    for root in workspace.roots()? {
        let context = project::context(Scope::Project, Some(&root), None)?;
        assigned.extend(
            workspace
                .project_sessions(&context, &sessions)?
                .into_iter()
                .map(|session| session.path.as_str()),
        );
    }
    Ok(sessions
        .iter()
        .filter(|session| !assigned.contains(session.path.as_str()))
        .cloned()
        .collect())
}

pub fn load_session(path: &str) -> Result<ChatSession> {
    let root = Workspace::new()?.sessions_root();
    read_session(&validated_session_path(&root, Path::new(path))?)
}

pub fn push(config: &Config, request: PushRequest) -> Result<SyncResult> {
    let selection = sync_selection(&request.resource)?;
    validate_skill_selection(selection, request.skill_name.as_deref())?;
    let context = requested_context(
        request.scope,
        request.project_root.as_deref(),
        request.project_key.as_deref(),
    )?;
    let _lock = sync_lock()?;
    let workspace = Workspace::new()?;
    let (config, mut database) = connected_database(config)?;
    database.transaction(|database| {
        let mut result = SyncResult::default();
        let mut local = workspace.discover(&context, selection)?;
        filter_local_skill(&mut local, request.skill_name.as_deref())?;
        let mut local = latest_local(local);
        let previous = if selection != ResourceSelection::Histories {
            latest_remote(database.pull(
                &config.email,
                &config.email,
                &context,
                selection.exact(),
                Rows::Index,
            )?)
        } else {
            BTreeMap::new()
        };
        let uploads = local
            .iter_mut()
            .map(|(key, resource)| {
                let visibility = previous.get(key).map_or(Visibility::Private, |row| {
                    resource.path.clone_from(&row.path);
                    row.visibility
                });
                (&*resource, visibility)
            })
            .collect::<Vec<_>>();
        result.uploaded += database.push_with_visibility(&config.email, &context, &uploads)?;
        result.resources = list_for_context(database, &config, &context, selection)?;
        Ok(result)
    })
}

pub fn pull(config: &Config, request: PullRequest) -> Result<SyncResult> {
    let selection = sync_selection(&request.resource)?;
    validate_skill_selection(selection, request.skill_name.as_deref())?;
    let context = requested_context(
        request.scope,
        request.project_root.as_deref(),
        request.project_key.as_deref(),
    )?;
    let _lock = sync_lock()?;
    let workspace = Workspace::new()?;
    let (config, mut database) = connected_database(config)?;
    database.transaction(|database| {
        let author = request.author.as_deref().unwrap_or(&config.email);
        let mut result = SyncResult::default();
        let mut remote = database.pull(
            &config.email,
            author,
            &context,
            selection.exact(),
            Rows::Full,
        )?;
        filter_remote_skill(&mut remote, request.skill_name.as_deref())?;
        let archived = remote.len();
        remote.retain(|row| !workspace.tracked_by_git(&context, row.kind, &row.path));
        if remote.is_empty() && archived > 0 {
            bail!("Git tracks these files in this checkout; pull them with Git instead");
        }

        let mut local_hashes = HashMap::<_, BTreeSet<_>>::new();
        for resource in workspace.discover(&context, selection)? {
            local_hashes
                .entry(resource_key(resource.kind, &resource.path))
                .or_default()
                .insert(resource.sha256());
        }
        let latest = latest_remote(remote);
        if !request.overwrite {
            result.conflicts += latest
                .iter()
                .filter(|(key, resource)| {
                    local_hashes.get(*key).is_some_and(|hashes| {
                        hashes.len() != 1 || !hashes.contains(&resource.sha256)
                    })
                })
                .count();
            if result.conflicts > 0 {
                return Ok(result);
            }
        }
        for resource in latest.into_values() {
            verify_remote(&resource)?;
            workspace.write(&context, &resource, &mut result)?;
        }
        result.resources = list_for_context(database, &config, &context, selection)?;
        if selection == ResourceSelection::Histories {
            clear_session_cache();
        }
        Ok(result)
    })
}

pub fn sync_history(config: &Config, request: HistorySyncRequest) -> Result<SyncResult> {
    let context = requested_context(
        Scope::Project,
        Some(&request.project_root),
        request.project_key.as_deref(),
    )?;
    let _lock = sync_lock()?;
    let workspace = Workspace::new()?;
    let (config, mut database) = connected_database(config)?;
    let (plan, mut result) = database.transaction(|database| {
        let plan = SessionPlan::prepare(&workspace, &config, database)?;
        let result = sync_context(
            &workspace,
            &config,
            database,
            &context,
            ResourceSelection::Histories,
        )?;
        Ok((plan, result))
    })?;
    plan.apply(&workspace, &mut result)?;
    Ok(result)
}

/// Synchronize owned skills, `AGENTS.md` files and histories, preserving existing visibility.
/// Sync everything in both directions and remember when it last worked.
pub fn sync_all(config: &Config) -> Result<SyncResult> {
    let result = sync_everything(config);
    let cancelled = crate::operation::check().is_err();
    if !cancelled {
        // The outcome matters more than the note about it.
        let _ = schedule::record(&config.database_url, result.as_ref().err());
    }
    result
}

fn sync_everything(config: &Config) -> Result<SyncResult> {
    let _lock = sync_lock()?;
    let workspace = Workspace::new()?;
    let mut contexts = Vec::new();
    for root in workspace.roots()? {
        contexts.push(project::context(Scope::Project, Some(&root), None)?);
    }
    contexts.push(global_context(workspace.claude.home()));
    let (config, mut database) = connected_database(config)?;
    let (plan, mut total) = database.transaction(|database| {
        let plan = SessionPlan::prepare(&workspace, &config, database)?;
        let mut total = SyncResult::default();
        for context in contexts {
            for selection in [
                ResourceSelection::Skills,
                ResourceSelection::Instructions,
                ResourceSelection::Histories,
            ] {
                let result = sync_context(&workspace, &config, database, &context, selection)
                    .with_context(|| {
                        format!(
                            "sync failed for {} {} ({selection:?})",
                            context.scope,
                            context.project_root.display()
                        )
                    })?;
                total.add(result);
            }
        }
        Ok((plan, total))
    })?;
    plan.apply(&workspace, &mut total)?;
    Ok(total)
}

fn sync_context(
    workspace: &Workspace,
    config: &Config,
    database: &mut Database,
    context: &SyncContext,
    selection: ResourceSelection,
) -> Result<SyncResult> {
    let mut result = SyncResult::default();
    let mut local = latest_local(workspace.discover(context, selection)?);
    let mut listed = database.pull(
        &config.email,
        &config.email,
        context,
        selection.exact(),
        Rows::Index,
    )?;
    listed.retain(|row| !workspace.tracked_by_git(context, row.kind, &row.path));
    if selection == ResourceSelection::Skills && context.scope == Scope::Global {
        let managed: Vec<_> = listed
            .extract_if(.., |row| is_managed_skill_path(&row.path))
            .map(|row| (context.scope, String::new(), row.path))
            .collect();
        database.delete_files(&config.email, ResourceKind::Skills, &managed)?;
    }
    let mut remote = latest_remote(listed);
    skip_removed(
        &mut local,
        &remote,
        &database.removals(&config.email)?,
        context,
    );
    if selection == ResourceSelection::Histories {
        for (key, row) in &remote {
            if !local.contains_key(key)
                && let Some(existing) = workspace.claude.existing_history(context, row)?
            {
                local.insert(key.clone(), existing);
            }
        }
        merge_prompt_history(
            workspace,
            config,
            database,
            context,
            &mut local,
            &mut remote,
            &mut result,
        )?;
    }
    let mut uploads = Vec::new();
    for (key, resource) in &mut local {
        let previous = remote.get(key);
        if history_direction(Some(resource), previous) == HistoryDirection::Upload {
            let visibility = previous.map_or(Visibility::Private, |row| {
                resource.path.clone_from(&row.path);
                row.visibility
            });
            uploads.push((&*resource, visibility));
        }
    }
    result.uploaded += database.push_with_visibility(&config.email, context, &uploads)?;
    for (key, resource) in &remote {
        let direction = history_direction(local.get(key), Some(resource));
        match direction {
            HistoryDirection::Upload => {}
            HistoryDirection::Unchanged => result.unchanged += 1,
            HistoryDirection::Download => {
                let resource = database.fetch(&config.email, context, resource)?;
                verify_remote(&resource)?;
                workspace.write(context, &resource, &mut result)?;
            }
        }
    }
    if selection == ResourceSelection::Histories {
        if context.scope == Scope::Project {
            let paths: BTreeSet<_> = local
                .values()
                .map(|resource| resource.path.clone())
                .chain(remote.into_values().map(|resource| resource.path))
                .collect();
            let name = context
                .project_root
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            database.record_project(&config.email, &context.project_key, &name)?;
            if !paths.is_empty() {
                save_project_sessions(context, paths)?;
            }
        }
        if result.written > 0 || result.metadata_updated > 0 {
            clear_session_cache();
        }
    }
    result.resources = list_for_context(database, config, context, selection)?;
    Ok(result)
}

/// Combine the prompts of both copies when they differ. Every device appends to
/// this file, so keeping only the newest copy would lose the others' prompts.
fn merge_prompt_history(
    workspace: &Workspace,
    config: &Config,
    database: &mut Database,
    context: &SyncContext,
    local: &mut ResourceMap<LocalResource>,
    remote: &mut ResourceMap<RemoteResource>,
    result: &mut SyncResult,
) -> Result<()> {
    let key = resource_key(ResourceKind::Histories, PROMPT_HISTORY);
    let (Some(mine), Some(theirs)) = (local.get(&key), remote.get(&key)) else {
        return Ok(());
    };
    if mine.sha256() == theirs.sha256 {
        return Ok(());
    }
    let theirs = database.fetch(&config.email, context, theirs)?;
    verify_remote(&theirs)?;
    // Read the file again: open sessions keep appending to it.
    let current = fs::read(&mine.source)
        .with_context(|| format!("could not read {}", mine.source.display()))?;
    let merged = merge::prompts(&current, &theirs.content);
    let modified_at = match &theirs.modified_at {
        Some(modified_at) if merged == theirs.content => *modified_at,
        _ if merged == current => mine.modified_at,
        _ => SystemTime::now(),
    };
    if merged != current {
        let resource = RemoteResource {
            content: merged.clone(),
            sha256: sha256(&merged),
            modified_at: Some(modified_at),
            ..theirs.clone()
        };
        workspace.write(context, &resource, result)?;
    }
    if merged != theirs.content {
        let resource = LocalResource {
            content: merged,
            modified_at,
            ..mine.clone()
        };
        result.uploaded += database.push_with_visibility(
            &config.email,
            context,
            &[(&resource, Visibility::Private)],
        )?;
    }
    local.remove(&key);
    remote.remove(&key);
    Ok(())
}

type ResourceMap<T> = BTreeMap<(&'static str, String), T>;

/// The removal a local file falls under: its skill, session or instruction file.
fn removal_group(
    resource_kind: ResourceKind,
    path: &str,
    context: &SyncContext,
) -> Option<(ResourceKind, String, String)> {
    match resource_kind {
        ResourceKind::Skills => skill_name(path).map(|name| {
            (
                resource_kind,
                context.database_project_key().to_owned(),
                name.to_owned(),
            )
        }),
        ResourceKind::Histories => {
            session_id(path).map(|id| (resource_kind, String::new(), id.to_owned()))
        }
        ResourceKind::Instructions => Some((
            resource_kind,
            context.database_project_key().to_owned(),
            path.to_owned(),
        )),
    }
}

/// Leave out local copies of removed skills and sessions so they are not
/// uploaded again. A group comes back once any of its local files is newer
/// than the removal, or once the archive holds it again (an explicit push or
/// another device's newer edit).
fn skip_removed(
    local: &mut ResourceMap<LocalResource>,
    remote: &ResourceMap<RemoteResource>,
    removals: &[crate::db::Removal],
    context: &SyncContext,
) {
    if removals.is_empty() {
        return;
    }
    let removed: HashMap<_, _> = removals
        .iter()
        .map(|removal| {
            (
                (
                    removal.kind,
                    removal.project_key.clone(),
                    removal.name.clone(),
                ),
                removal.removed_at,
            )
        })
        .collect();
    let stored: std::collections::HashSet<_> = remote
        .values()
        .filter_map(|resource| removal_group(resource.kind, &resource.path, context))
        .collect();
    let mut newest = HashMap::new();
    for resource in local.values() {
        if let Some(group) = removal_group(resource.kind, &resource.path, context) {
            let time = newest.entry(group).or_insert(resource.modified_at);
            *time = (*time).max(resource.modified_at);
        }
    }
    local.retain(|_, resource| {
        let Some(group) = removal_group(resource.kind, &resource.path, context) else {
            return true;
        };
        match removed.get(&group) {
            Some(removed_at) if !stored.contains(&group) => newest[&group] > *removed_at,
            _ => true,
        }
    });
}

fn sync_lock() -> Result<fs::File> {
    let path = config_path()?.with_file_name("sync.lock");
    let lock = open_lock(&path)?;
    loop {
        crate::operation::check()?;
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => break,
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(lock)
}

fn resource_key(kind: ResourceKind, path: &str) -> (&'static str, String) {
    let path = match kind {
        ResourceKind::Skills | ResourceKind::Instructions => path.to_owned(),
        ResourceKind::Histories => history_key(path),
    };
    (kind.as_str(), path)
}

/// Claude stores transcripts under an encoded working directory that differs
/// between devices. Match them by session file instead of by that directory.
fn history_key(path: &str) -> String {
    match path
        .strip_prefix("claude/projects/")
        .and_then(|rest| rest.split_once('/'))
    {
        Some((_, session)) => format!("claude/projects/*/{session}"),
        None => path.to_owned(),
    }
}

fn latest_local(resources: Vec<LocalResource>) -> BTreeMap<(&'static str, String), LocalResource> {
    let mut latest = BTreeMap::new();
    for resource in resources {
        let key = resource_key(resource.kind, &resource.path);
        match latest.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(resource);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if resource.modified_at > entry.get().modified_at {
                    entry.insert(resource);
                }
            }
        }
    }
    latest
}

fn latest_remote(
    resources: Vec<RemoteResource>,
) -> BTreeMap<(&'static str, String), RemoteResource> {
    let mut latest = BTreeMap::new();
    for resource in resources {
        let key = resource_key(resource.kind, &resource.path);
        match latest.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(resource);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let previous = entry.get();
                if (resource.modified_at, resource.sync_version)
                    > (previous.modified_at, previous.sync_version)
                {
                    entry.insert(resource);
                }
            }
        }
    }
    latest
}

fn connected_database(config: &Config) -> Result<(Config, Database)> {
    let config = config.clone().resolve_identity()?;
    let mut database = Database::connect(&config.database_url, config.tls_ca_cert.as_deref())?;
    database.migrate()?;
    database.register_user(&config.email)?;
    Ok((config, database))
}

fn project_view(context: SyncContext, sessions: &[&SessionSummary]) -> ProjectView {
    let root = context.project_root;
    ProjectView {
        key: context.project_key,
        name: root
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("Project")
            .to_owned(),
        path: root.display().to_string(),
        session_count: sessions.len(),
        latest_session_at: sessions
            .iter()
            .filter_map(|session| session.started_at.clone())
            .max(),
    }
}

fn project_sessions_path(context: &SyncContext) -> Result<PathBuf> {
    Ok(config_path()?
        .with_file_name("project-sessions")
        .join(format!("{}.json", sha256(context.project_key.as_bytes()))))
}

fn read_project_sessions(context: &SyncContext) -> Result<BTreeSet<String>> {
    let path = project_sessions_path(context)?;
    match fs::read(&path) {
        Ok(content) => serde_json::from_slice::<BTreeSet<String>>(&content)
            .map(|paths| paths.iter().map(|path| history_key(path)).collect())
            .with_context(|| format!("could not parse {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn save_project_sessions(context: &SyncContext, paths: BTreeSet<String>) -> Result<()> {
    let mut indexed = read_project_sessions(context)?;
    let previous_count = indexed.len();
    indexed.extend(paths.iter().map(|path| history_key(path)));
    if indexed.len() == previous_count {
        return Ok(());
    }
    let path = project_sessions_path(context)?;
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

fn visible_skill_file(path: &str) -> bool {
    if path.split('/').any(|part| part.starts_with('.')) {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    ![
        "metadata.yaml",
        "metadata.yml",
        "metadata.json",
        "Thumbs.db",
        "desktop.ini",
    ]
    .iter()
    .any(|metadata| name.eq_ignore_ascii_case(metadata))
}

fn collect_skills(
    workspace: &Workspace,
    context: SyncContext,
    skills: &mut BTreeMap<String, SkillView>,
) -> Result<()> {
    let local = workspace.discover(&context, ResourceSelection::Skills)?;
    for resource in latest_local(local).into_values() {
        let Some((name, relative)) = skill_path_parts(&resource.path) else {
            continue;
        };
        if !visible_skill_file(relative) {
            continue;
        }
        let name = name.to_owned();
        let relative = relative.to_owned();
        let id = format!("{}:{}:{name}", context.scope, context.project_key);
        let skill = skills.entry(id.clone()).or_insert_with(|| SkillView {
            id,
            name,
            scope: context.scope,
            project_key: context.project_key.clone(),
            project_path: (context.scope == Scope::Project)
                .then(|| context.project_root.display().to_string()),
            files: Vec::new(),
        });
        let Ok(content) = String::from_utf8(resource.content) else {
            continue;
        };
        skill.files.push(SkillFileView {
            path: resource.path,
            title: relative.clone(),
            content,
        });
    }
    for skill in skills.values_mut() {
        sort_skill_files(&mut skill.files);
    }
    Ok(())
}

fn sort_skill_files(files: &mut [SkillFileView]) {
    files.sort_by(|left, right| {
        let left_rank = usize::from(left.title != "SKILL.md");
        let right_rank = usize::from(right.title != "SKILL.md");
        (left_rank, &left.title).cmp(&(right_rank, &right.title))
    });
}

fn validate_skill_selection(
    selection: ResourceSelection,
    requested_name: Option<&str>,
) -> Result<()> {
    let Some(name) = requested_name else {
        return Ok(());
    };
    if selection != ResourceSelection::Skills {
        bail!("an individual skill can only be selected for skill sync");
    }
    if name.trim().is_empty() || name.contains(['/', '\\']) {
        bail!("invalid skill name `{name}`");
    }
    Ok(())
}

fn filter_local_skill(
    resources: &mut Vec<LocalResource>,
    requested_name: Option<&str>,
) -> Result<()> {
    let Some(name) = requested_name else {
        return Ok(());
    };
    resources.retain(|resource| skill_name(&resource.path) == Some(name));
    if resources.is_empty() {
        bail!("local skill `{name}` was not found");
    }
    Ok(())
}

fn filter_remote_skill(
    resources: &mut Vec<crate::model::RemoteResource>,
    requested_name: Option<&str>,
) -> Result<()> {
    let Some(name) = requested_name else {
        return Ok(());
    };
    resources.retain(|resource| skill_name(&resource.path) == Some(name));
    if resources.is_empty() {
        bail!("remote skill `{name}` was not found");
    }
    Ok(())
}

fn verify_remote(resource: &crate::model::RemoteResource) -> Result<()> {
    if sha256(&resource.content) != resource.sha256 {
        bail!(
            "downloaded resource {} failed its integrity check",
            resource.path
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HistoryDirection {
    Upload,
    Download,
    Unchanged,
}

fn history_direction(
    local: Option<&LocalResource>,
    remote: Option<&crate::model::RemoteResource>,
) -> HistoryDirection {
    match (local, remote) {
        (Some(_), None) => HistoryDirection::Upload,
        (None, Some(_)) => HistoryDirection::Download,
        (None, None) => HistoryDirection::Unchanged,
        (Some(local), Some(remote)) => match remote.modified_at {
            None => HistoryDirection::Upload,
            Some(remote_modified_at)
                if system_times_match(local.modified_at, remote_modified_at)
                    && local.sha256() == remote.sha256 =>
            {
                HistoryDirection::Unchanged
            }
            Some(remote_modified_at) => {
                match chrono::DateTime::<chrono::Utc>::from(local.modified_at)
                    .timestamp_micros()
                    .cmp(
                        &chrono::DateTime::<chrono::Utc>::from(remote_modified_at)
                            .timestamp_micros(),
                    ) {
                    std::cmp::Ordering::Greater => HistoryDirection::Upload,
                    std::cmp::Ordering::Less => HistoryDirection::Download,
                    std::cmp::Ordering::Equal if local.sha256() == remote.sha256 => {
                        HistoryDirection::Unchanged
                    }
                    std::cmp::Ordering::Equal => HistoryDirection::Download,
                }
            }
        },
    }
}

fn list_for_context(
    database: &mut Database,
    config: &Config,
    context: &SyncContext,
    selection: ResourceSelection,
) -> Result<Vec<ResourceSummary>> {
    database.list(ListFilter {
        viewer_email: &config.email,
        scope: Some(context.scope),
        kind: selection.exact(),
        project_key: (context.scope == Scope::Project).then_some(context.database_project_key()),
        visibility: None,
        author: Some(&config.email),
    })
}

fn sync_selection(value: &str) -> Result<ResourceSelection> {
    match value {
        "skills" => Ok(ResourceSelection::Skills),
        "histories" | "history" => Ok(ResourceSelection::Histories),
        "instructions" => Ok(ResourceSelection::Instructions),
        "all" => bail!("select skills, instructions or histories in the app"),
        _ => bail!("unknown resource type `{value}`"),
    }
}

fn requested_context(
    scope: Scope,
    project_root: Option<&str>,
    project_key: Option<&str>,
) -> Result<SyncContext> {
    if scope == Scope::Project && project_root.is_none() {
        bail!("select a project before synchronizing project resources");
    }
    project::context(scope, project_root.map(Path::new), project_key)
}

fn global_context(home: &Path) -> SyncContext {
    SyncContext {
        scope: Scope::Global,
        project_root: home.to_path_buf(),
        project_key: String::new(),
    }
}

fn path_belongs_to(candidate: &str, root: &Path) -> bool {
    if candidate.is_empty() {
        return false;
    }
    let candidate = fs::canonicalize(candidate).unwrap_or_else(|_| PathBuf::from(candidate));
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    candidate.starts_with(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource(kind: ResourceKind, path: &str) -> LocalResource {
        LocalResource {
            kind,
            path: path.to_owned(),
            content: Vec::new(),
            source: PathBuf::new(),
            modified_at: SystemTime::UNIX_EPOCH,
        }
    }

    fn remote_history(
        content: &[u8],
        modified_at: Option<SystemTime>,
    ) -> crate::model::RemoteResource {
        crate::model::RemoteResource {
            kind: ResourceKind::Histories,
            path: "claude/projects/p/a.jsonl".to_owned(),
            content: content.to_vec(),
            sha256: sha256(content),
            visibility: Visibility::Private,
            author_email: "author@example.com".to_owned(),
            sync_version: 1,
            modified_at,
        }
    }

    #[test]
    fn claude_transcripts_match_across_project_directories() {
        let key = |path| resource_key(ResourceKind::Histories, path);
        assert_eq!(
            key("claude/projects/-home-a-app/s.jsonl"),
            key("claude/projects/-Users-b-app/s.jsonl")
        );
        assert_ne!(
            key("claude/projects/a/s.jsonl"),
            key("claude/projects/a/s/subagents/x.jsonl")
        );
        assert_eq!(key("claude/history.jsonl").1, "claude/history.jsonl");
    }

    #[test]
    fn removed_skills_and_sessions_are_not_uploaded_again_until_they_change() {
        use std::time::Duration;
        let removed_at = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let at = |seconds, kind, path| LocalResource {
            modified_at: SystemTime::UNIX_EPOCH + Duration::from_secs(seconds),
            ..resource(kind, path)
        };
        let global = global_context(Path::new("/claude"));
        let removal = |kind, name: &str| crate::db::Removal {
            kind,
            project_key: String::new(),
            name: name.to_owned(),
            removed_at,
        };
        let removals = [
            removal(ResourceKind::Skills, "old"),
            removal(ResourceKind::Skills, "edited"),
            removal(ResourceKind::Skills, "pushed"),
            removal(ResourceKind::Histories, "s1"),
            removal(ResourceKind::Instructions, "AGENTS.md"),
        ];
        let mut local = latest_local(vec![
            at(50, ResourceKind::Skills, "skills/old/SKILL.md"),
            at(50, ResourceKind::Skills, "skills/edited/SKILL.md"),
            at(150, ResourceKind::Skills, "skills/edited/notes.md"),
            at(50, ResourceKind::Skills, "skills/pushed/SKILL.md"),
            at(50, ResourceKind::Skills, "skills/kept/SKILL.md"),
            at(50, ResourceKind::Histories, "claude/projects/p/s1.jsonl"),
            at(
                50,
                ResourceKind::Histories,
                "claude/projects/p/s1/subagents/a.jsonl",
            ),
            at(50, ResourceKind::Histories, "claude/projects/p/s2.jsonl"),
            at(50, ResourceKind::Histories, "claude/history.jsonl"),
            at(50, ResourceKind::Instructions, "AGENTS.md"),
        ]);
        let remote = latest_remote(vec![crate::model::RemoteResource {
            kind: ResourceKind::Skills,
            path: "skills/pushed/SKILL.md".into(),
            ..remote_history(b"", None)
        }]);
        skip_removed(&mut local, &remote, &removals, &global);
        let paths: Vec<_> = local
            .values()
            .map(|resource| resource.path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "claude/history.jsonl",
                "claude/projects/p/s2.jsonl",
                "skills/edited/SKILL.md",
                "skills/edited/notes.md",
                "skills/kept/SKILL.md",
                "skills/pushed/SKILL.md",
            ]
        );
    }

    #[test]
    fn only_skill_instruction_and_history_sync_is_accepted() {
        assert!(sync_selection("instructions").is_ok());
        assert!(sync_selection("all").is_err());
        assert!(sync_selection("tools").is_err());
    }

    #[test]
    fn individual_skill_sync_keeps_only_the_requested_skill() {
        let mut resources = vec![
            resource(ResourceKind::Skills, "skills/one/SKILL.md"),
            resource(ResourceKind::Skills, "skills/one/reference.md"),
            resource(ResourceKind::Skills, "skills/two/SKILL.md"),
        ];

        filter_local_skill(&mut resources, Some("one")).unwrap();

        assert_eq!(resources.len(), 2);
        assert!(
            resources
                .iter()
                .all(|item| skill_name(&item.path) == Some("one"))
        );
    }

    #[test]
    fn individual_skill_name_cannot_escape_its_directory() {
        assert!(validate_skill_selection(ResourceSelection::Skills, Some("../secret")).is_err());
        assert!(validate_skill_selection(ResourceSelection::Histories, Some("skill")).is_err());
    }

    #[test]
    fn history_sync_uses_original_modification_times() {
        let mut local = resource(ResourceKind::Histories, "claude/projects/p/a.jsonl");
        local.content = b"local".to_vec();
        local.modified_at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(20);
        let older_remote = remote_history(
            b"remote",
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10)),
        );
        let newer_remote = remote_history(
            b"remote",
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(30)),
        );

        assert_eq!(
            history_direction(Some(&local), Some(&older_remote)),
            HistoryDirection::Upload
        );
        assert_eq!(
            history_direction(Some(&local), Some(&newer_remote)),
            HistoryDirection::Download
        );
    }

    #[test]
    fn sync_does_not_reupload_unchanged_files_after_timestamp_roundtrip() {
        let mut local = resource(ResourceKind::Skills, "skills/test/SKILL.md");
        local.content = b"same content".to_vec();
        local.modified_at = SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos(1_234_567_890);
        let mut remote = remote_history(
            b"same content",
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_micros(1_234_567)),
        );
        remote.kind = ResourceKind::Skills;
        assert_eq!(
            history_direction(Some(&local), Some(&remote)),
            HistoryDirection::Unchanged
        );
    }

    #[test]
    fn sync_prefers_remote_when_different_files_have_the_same_stored_timestamp() {
        let mut local = resource(ResourceKind::Histories, "claude/projects/p/a.jsonl");
        let stored_time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100);
        local.modified_at = stored_time + std::time::Duration::from_nanos(999);
        let remote = remote_history(b"remote", Some(stored_time));
        assert_eq!(
            history_direction(Some(&local), Some(&remote)),
            HistoryDirection::Download
        );
    }

    #[test]
    fn history_sync_uploads_when_remote_timestamp_is_legacy() {
        let local = resource(ResourceKind::Histories, "claude/projects/p/a.jsonl");
        let remote = remote_history(b"remote", None);

        assert_eq!(
            history_direction(Some(&local), Some(&remote)),
            HistoryDirection::Upload
        );
    }
}
