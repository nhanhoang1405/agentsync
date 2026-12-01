//! Application services shared by the terminal UI and CLI.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    agent::{AgentAdapter, WriteOutcome, adapter},
    config::{Config, config_path, open_lock},
    db::{Database, ListFilter},
    history::{
        ChatSession, SessionSummary, clear_session_cache, discover_agent_sessions,
        read_agent_session, validated_session_path,
    },
    model::{
        AgentName, LocalResource, RemoteResource, ResourceKind, ResourceSelection, ResourceSummary,
        Scope, SyncContext, Visibility, sha256, skill_name, skill_path_parts, system_times_match,
    },
    project,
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
    pub default_visibility: Visibility,
    #[serde(default)]
    pub skill_visibility: HashMap<String, Visibility>,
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
    pub resources: Vec<ResourceSummary>,
}

// Keep the original skills namespace so existing versions remain readable.
const SKILL_ARCHIVE: AgentName = AgentName::Codex;

fn archives(selection: ResourceSelection) -> &'static [AgentName] {
    match selection {
        ResourceSelection::Histories => &[AgentName::Codex, AgentName::Claude],
        _ => &[SKILL_ARCHIVE],
    }
}
pub const ARCHIVED_SESSIONS: &str = "";

struct Workspace {
    codex: Box<dyn AgentAdapter>,
    claude: Box<dyn AgentAdapter>,
}

impl Workspace {
    fn new() -> Result<Self> {
        Ok(Self {
            codex: adapter(AgentName::Codex)?,
            claude: adapter(AgentName::Claude)?,
        })
    }

    fn roots(&self) -> Result<BTreeSet<PathBuf>> {
        let mut roots = BTreeSet::from_iter(self.codex.known_project_roots()?);
        roots.extend(self.claude.known_project_roots()?);
        Ok(roots)
    }

    fn sessions(&self) -> Result<Vec<SessionSummary>> {
        let mut sessions = Vec::new();
        for (agent, root) in self.session_roots() {
            sessions.extend(discover_agent_sessions(&root, agent)?);
        }
        sessions.sort_by(|left, right| right.started_at.cmp(&left.started_at));
        Ok(sessions)
    }

    fn session_roots(&self) -> [(AgentName, PathBuf); 2] {
        [
            (AgentName::Codex, self.codex.home().join("sessions")),
            (AgentName::Claude, self.claude.home().join("projects")),
        ]
    }

    fn project_sessions<'a>(
        &self,
        context: &SyncContext,
        sessions: &'a [SessionSummary],
    ) -> Result<Vec<&'a SessionSummary>> {
        let indexed = read_project_sessions(context)?;
        let codex_root = self.codex.home().join("sessions");
        let claude_root = self.claude.home().join("projects");
        Ok(sessions
            .iter()
            .filter(|session| {
                if path_belongs_to(&session.project_path, &context.project_root) {
                    return true;
                }
                let (root, archive) = match session.agent {
                    AgentName::Codex => (&codex_root, "sessions"),
                    AgentName::Claude => (&claude_root, "claude/projects"),
                };
                Path::new(&session.path)
                    .strip_prefix(root)
                    .ok()
                    .and_then(|relative| {
                        crate::agent::archive_path(&Path::new(archive).join(relative)).ok()
                    })
                    .is_some_and(|path| indexed.contains(&path))
            })
            .collect())
    }

    fn discover(
        &self,
        context: &SyncContext,
        selection: ResourceSelection,
        archive: AgentName,
    ) -> Result<Vec<LocalResource>> {
        if archive == AgentName::Claude {
            return Ok(self.claude.discover(context, selection)?.resources);
        }
        let mut resources = self.codex.discover(context, selection)?.resources;
        if selection == ResourceSelection::Skills {
            resources.extend(self.claude.discover(context, selection)?.resources);
        }
        Ok(resources)
    }

    fn write(
        &self,
        context: &SyncContext,
        resource: &RemoteResource,
        result: &mut SyncResult,
    ) -> Result<()> {
        match resource.kind {
            ResourceKind::Histories if resource.path.starts_with("claude/") => {
                result.record(self.claude.write(context, resource)?);
            }
            ResourceKind::Skills => {
                let claude_active = self.claude.home().is_dir()
                    || (context.scope == Scope::Project
                        && context.project_root.join(".claude").is_dir());
                let codex_active = self.codex.home().is_dir()
                    || !claude_active
                    || (context.scope == Scope::Project
                        && [".agents/skills", ".codex"]
                            .iter()
                            .any(|path| context.project_root.join(path).is_dir()));
                if codex_active {
                    if let Some(other_path) = alternate_project_skill_path(&resource.path)
                        && let Some((_, relative)) = skill_path_parts(&resource.path)
                    {
                        let skill_directory_exists = |path: &str| {
                            let directory =
                                path[..path.len() - relative.len()].trim_end_matches('/');
                            context.project_root.join(directory).is_dir()
                        };
                        let current_exists = skill_directory_exists(&resource.path);
                        let other_exists = skill_directory_exists(&other_path);
                        let write_current = current_exists
                            || (!other_exists && resource.path.starts_with(".agents/skills/"));
                        if other_exists || !write_current {
                            let mut alias = resource.clone();
                            alias.path = other_path;
                            result.record(self.codex.write(context, &alias)?);
                        }
                        if write_current {
                            result.record(self.codex.write(context, resource)?);
                        }
                    } else {
                        result.record(self.codex.write(context, resource)?);
                    }
                }
                if claude_active {
                    result.record(self.claude.write(context, resource)?);
                }
            }
            _ => result.record(self.codex.write(context, resource)?),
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

pub fn list_skills() -> Result<Vec<SkillView>> {
    let workspace = Workspace::new()?;
    let mut skills = BTreeMap::new();
    collect_skills(
        &workspace,
        global_context(workspace.codex.home()),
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
    let stored = database.skills(&config.email, SKILL_ARCHIVE)?;
    let mut skills = BTreeMap::new();

    let mut latest = BTreeMap::new();
    for item in stored {
        let resource = &item.resource;
        let key = (
            resource.author_email.clone(),
            item.scope.as_str(),
            item.project_key.clone(),
            logical_path(&resource.path).into_owned(),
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
    let workspace = Workspace::new()?;
    for (agent, root) in workspace.session_roots() {
        if let Ok(path) = validated_session_path(&root, Path::new(path)) {
            return read_agent_session(&path, agent);
        }
    }
    bail!("session path is outside the agent sessions directories");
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
    let mut result = SyncResult::default();
    for &archive in archives(selection) {
        let mut local = workspace.discover(&context, selection, archive)?;
        filter_local_skill(&mut local, request.skill_name.as_deref())?;
        let mut local = latest_local(local);
        if selection == ResourceSelection::Skills {
            let remote = database.pull(
                &config.email,
                &config.email,
                archive,
                &context,
                selection.exact(),
            )?;
            let remote = latest_remote(remote);
            for (path, resource) in &mut local {
                if let Some(remote) = remote.get(path) {
                    resource.path.clone_from(&remote.path);
                }
            }
        }
        let uploads = local
            .values()
            .map(|resource| (resource, upload_visibility(resource, &request)))
            .collect::<Vec<_>>();
        result.uploaded +=
            database.push_with_visibility(&config.email, archive, &context, &uploads)?;
        result.resources.extend(list_for_context(
            &mut database,
            &config,
            &context,
            selection,
            archive,
        )?);
    }
    Ok(result)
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
    let author = request.author.as_deref().unwrap_or(&config.email);
    let mut result = SyncResult::default();
    for &archive in archives(selection) {
        let mut remote =
            database.pull(&config.email, author, archive, &context, selection.exact())?;
        filter_remote_skill(&mut remote, request.skill_name.as_deref())?;

        let mut local_hashes = HashMap::<_, BTreeSet<_>>::new();
        for resource in workspace.discover(&context, selection, archive)? {
            local_hashes
                .entry(resource_key(resource.kind, &resource.path))
                .or_default()
                .insert(resource.sha256());
        }
        for (key, resource) in latest_remote(remote) {
            verify_remote(&resource)?;
            if !request.overwrite
                && local_hashes
                    .get(&key)
                    .is_some_and(|hashes| hashes.len() != 1 || !hashes.contains(&resource.sha256))
            {
                result.conflicts += 1;
                continue;
            }
            workspace.write(&context, &resource, &mut result)?;
        }
        result.resources.extend(list_for_context(
            &mut database,
            &config,
            &context,
            selection,
            archive,
        )?);
    }
    if selection == ResourceSelection::Histories {
        clear_session_cache();
    }
    Ok(result)
}

pub fn sync_history(config: &Config, request: HistorySyncRequest) -> Result<SyncResult> {
    let context = requested_context(
        Scope::Project,
        Some(&request.project_root),
        request.project_key.as_deref(),
    )?;
    let _lock = sync_lock()?;
    let (config, mut database) = connected_database(config)?;
    sync_selection_in_context(
        &Workspace::new()?,
        &config,
        &mut database,
        &context,
        ResourceSelection::Histories,
    )
}

/// Synchronize owned skills and histories, preserving existing visibility.
pub fn sync_all(config: &Config) -> Result<SyncResult> {
    let _lock = sync_lock()?;
    let workspace = Workspace::new()?;
    let mut contexts = vec![global_context(workspace.codex.home())];
    for root in workspace.roots()? {
        contexts.push(project::context(Scope::Project, Some(&root), None)?);
    }
    let (config, mut database) = connected_database(config)?;
    let mut total = SyncResult::default();
    for context in contexts {
        for selection in [ResourceSelection::Skills, ResourceSelection::Histories] {
            let result = sync_selection_in_context(&workspace, &config, &mut database, &context, selection).with_context(||
                format!("sync failed for {} {} ({selection:?}); earlier operations may already have completed",
                    context.scope, context.project_root.display()))?;
            total.add(result);
        }
    }
    Ok(total)
}

fn sync_selection_in_context(
    workspace: &Workspace,
    config: &Config,
    database: &mut Database,
    context: &SyncContext,
    selection: ResourceSelection,
) -> Result<SyncResult> {
    let mut total = SyncResult::default();
    for &archive in archives(selection) {
        total.add(sync_context(
            workspace, config, database, context, selection, archive,
        )?);
    }
    Ok(total)
}

fn sync_context(
    workspace: &Workspace,
    config: &Config,
    database: &mut Database,
    context: &SyncContext,
    selection: ResourceSelection,
    archive: AgentName,
) -> Result<SyncResult> {
    let mut local = latest_local(workspace.discover(context, selection, archive)?);
    let remote = latest_remote(database.pull(
        &config.email,
        &config.email,
        archive,
        context,
        selection.exact(),
    )?);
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
    let mut result = SyncResult {
        uploaded: database.push_with_visibility(&config.email, archive, context, &uploads)?,
        ..SyncResult::default()
    };
    if selection == ResourceSelection::Skills {
        for (resource, visibility) in uploads {
            workspace.write(
                context,
                &RemoteResource {
                    kind: resource.kind,
                    path: resource.path.clone(),
                    content: resource.content.clone(),
                    sha256: resource.sha256(),
                    visibility,
                    author_email: config.email.clone(),
                    sync_version: 0,
                    modified_at: Some(resource.modified_at),
                },
                &mut result,
            )?;
        }
    }
    for (key, resource) in &remote {
        let direction = history_direction(local.get(key), Some(resource));
        match direction {
            HistoryDirection::Upload => {}
            HistoryDirection::Unchanged if selection != ResourceSelection::Skills => {
                result.unchanged += 1
            }
            HistoryDirection::Download | HistoryDirection::Unchanged => {
                verify_remote(resource)?;
                workspace.write(context, resource, &mut result)?;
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
            if !paths.is_empty() {
                save_project_sessions(context, paths)?;
            }
        }
        clear_session_cache();
    }
    result.resources = list_for_context(database, config, context, selection, archive)?;
    Ok(result)
}

fn sync_lock() -> Result<fs::File> {
    let path = config_path()?.with_file_name("sync.lock");
    let lock = open_lock(&path)?;
    fs2::FileExt::lock_exclusive(&lock).context("could not lock local sync")?;
    Ok(lock)
}

fn alternate_project_skill_path(path: &str) -> Option<String> {
    if let Some(relative) = path.strip_prefix(".agents/skills/") {
        Some(format!(".codex/skills/{relative}"))
    } else {
        path.strip_prefix(".codex/skills/")
            .map(|relative| format!(".agents/skills/{relative}"))
    }
}

fn logical_path(path: &str) -> std::borrow::Cow<'_, str> {
    match path.strip_prefix(".codex/skills/") {
        Some(relative) => format!(".agents/skills/{relative}").into(),
        None => path.into(),
    }
}

fn resource_key(kind: ResourceKind, path: &str) -> (&'static str, String) {
    let path = if kind == ResourceKind::Skills {
        logical_path(path).into_owned()
    } else {
        path.to_owned()
    };
    (kind.as_str(), path)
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
        Ok(content) => serde_json::from_slice(&content)
            .with_context(|| format!("could not parse {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn save_project_sessions(context: &SyncContext, paths: BTreeSet<String>) -> Result<()> {
    let mut indexed = read_project_sessions(context)?;
    let previous_count = indexed.len();
    indexed.extend(paths);
    if indexed.len() == previous_count {
        return Ok(());
    }
    let path = project_sessions_path(context)?;
    let parent = path
        .parent()
        .context("project sessions index has no parent")?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&serde_json::to_vec(&indexed)?)?;
    temporary
        .persist(&path)
        .with_context(|| format!("could not replace {}", path.display()))?;
    Ok(())
}

fn collect_skills(
    workspace: &Workspace,
    context: SyncContext,
    skills: &mut BTreeMap<String, SkillView>,
) -> Result<()> {
    let local = workspace.discover(&context, ResourceSelection::Skills, SKILL_ARCHIVE)?;
    for resource in latest_local(local).into_values() {
        let Some((name, relative)) = skill_path_parts(&resource.path) else {
            continue;
        };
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
            Some(remote_modified_at) => match local.modified_at.cmp(&remote_modified_at) {
                std::cmp::Ordering::Greater => HistoryDirection::Upload,
                std::cmp::Ordering::Less => HistoryDirection::Download,
                std::cmp::Ordering::Equal if local.sha256() == remote.sha256 => {
                    HistoryDirection::Unchanged
                }
                std::cmp::Ordering::Equal => HistoryDirection::Download,
            },
        },
    }
}

fn upload_visibility(resource: &LocalResource, request: &PushRequest) -> Visibility {
    if resource.kind == ResourceKind::Histories {
        return Visibility::Private;
    }
    if resource.kind == ResourceKind::Skills
        && let Some(name) = skill_name(&resource.path)
        && let Some(visibility) = request.skill_visibility.get(name)
    {
        return *visibility;
    }
    request.default_visibility
}

fn list_for_context(
    database: &mut Database,
    config: &Config,
    context: &SyncContext,
    selection: ResourceSelection,
    archive: AgentName,
) -> Result<Vec<ResourceSummary>> {
    database.list(ListFilter {
        viewer_email: &config.email,
        agent: archive,
        scope: Some(context.scope),
        kind: selection.exact(),
        project_key: (context.scope == Scope::Project).then_some(context.database_project_key()),
        visibility: None,
        author: Some(&config.email),
    })
}

fn sync_selection(value: &str) -> Result<ResourceSelection> {
    match value {
        "tools" => Ok(ResourceSelection::Tools),
        "skills" => Ok(ResourceSelection::Skills),
        "histories" | "history" => Ok(ResourceSelection::Histories),
        "all" => bail!("select tools, skills, or histories in the app"),
        "instructions" => bail!("the app does not synchronize AGENTS.md files"),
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
    use std::time::SystemTime;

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

    fn request() -> PushRequest {
        PushRequest {
            scope: Scope::Global,
            project_root: None,
            project_key: None,
            resource: "all".to_owned(),
            default_visibility: Visibility::Public,
            skill_visibility: HashMap::from([("private-skill".to_owned(), Visibility::Private)]),
            skill_name: None,
        }
    }

    fn remote_history(
        content: &[u8],
        modified_at: Option<SystemTime>,
    ) -> crate::model::RemoteResource {
        crate::model::RemoteResource {
            kind: ResourceKind::Histories,
            path: "sessions/a.jsonl".to_owned(),
            content: content.to_vec(),
            sha256: sha256(content),
            visibility: Visibility::Private,
            author_email: "author@example.com".to_owned(),
            sync_version: 1,
            modified_at,
        }
    }

    #[test]
    fn histories_cannot_be_made_public() {
        assert_eq!(
            upload_visibility(
                &resource(ResourceKind::Histories, "sessions/a.jsonl"),
                &request()
            ),
            Visibility::Private
        );
    }

    #[test]
    fn skills_can_override_the_default_visibility() {
        assert_eq!(
            upload_visibility(
                &resource(ResourceKind::Skills, "skills/private-skill/SKILL.md"),
                &request()
            ),
            Visibility::Private
        );
    }

    #[test]
    fn instruction_sync_is_rejected() {
        assert!(sync_selection("instructions").is_err());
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
        let mut local = resource(ResourceKind::Histories, "sessions/a.jsonl");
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
    fn history_sync_uploads_when_remote_timestamp_is_legacy() {
        let local = resource(ResourceKind::Histories, "sessions/a.jsonl");
        let remote = remote_history(b"remote", None);

        assert_eq!(
            history_direction(Some(&local), Some(&remote)),
            HistoryDirection::Upload
        );
    }
}
