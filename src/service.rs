//! Application services shared by the terminal UI and CLI.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    agent::{MissingPlugin, WriteOutcome, is_managed_skill_path},
    config::{Config, config_path, open_lock},
    db::{CodexData, Database, FileId, FileVersion},
    documents::{self, Run},
    exclusion::Excluded,
    history::{
        ChatSession, SessionSummary, clear_session_cache, read_session, validated_session_path,
    },
    manifest::Manifest,
    merge,
    model::{
        LocalResource, RemoteResource, ResourceKind, ResourceSelection, Rows, Scope, SyncContext,
        Visibility, session_id, sha256, skill_name, skill_path_parts, system_times_match,
    },
    project, schedule, sessions,
    workspace::{Checkout, Workspace, history_key, indexed_sessions, save_project_sessions},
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

/// The instruction, memory or configuration files of one scope: this device's
/// global files or one project's files.
#[derive(Clone, Debug)]
pub struct DocumentSetView {
    pub kind: ResourceKind,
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
    /// Plugins the local settings enable that are not installed on this device.
    pub missing_plugins: Vec<MissingPlugin>,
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
    /// Files changed on both sides whose losing copy was kept.
    pub kept: usize,
    /// Files deleted on one side because the other side deleted them.
    pub deleted: usize,
    /// Sessions moved into the folder `claude --resume` reads for their checkout.
    pub relocated: usize,
    /// Sessions removed after 30 days without activity.
    pub expired: usize,
}

pub const ARCHIVED_SESSIONS: &str = "";

/// The prompt history every session on a device appends to.
const PROMPT_HISTORY: &str = "claude/history.jsonl";

/// Session housekeeping decided inside a sync transaction and applied to local
/// files once it commits, so a cancelled sync leaves them alone.
struct SessionPlan {
    checkouts: Vec<sessions::Checkout>,
    placements: HashMap<String, PathBuf>,
    expired: BTreeSet<String>,
    now: SystemTime,
}

impl SessionPlan {
    /// Load what a sync needs to know, expire idle sessions in the archive and
    /// choose where the others belong.
    fn prepare<'a>(
        workspace: &'a Workspace,
        config: &'a Config,
        checkouts: &[Checkout],
        database: &mut Database,
        expires: bool,
    ) -> Result<(Self, Run<'a>)> {
        let now = SystemTime::now();
        let mut manifest = Manifest::load(&config.database_url)?;
        for checkout in checkouts {
            manifest.remember_checkout(&checkout.context.project_root, &checkout.main.project_key);
        }
        let mut files = database.session_files(&config.email)?;
        let mut local = sessions::local_sessions(&workspace.sessions_root())?;
        let excluded = Excluded::new(
            database.excluded_projects(&config.email)?,
            manifest.checkouts(),
            &files,
            &local,
            indexed_sessions,
        )?;
        files.retain(|file| !excluded.session(&file.path));
        local.retain(|session| !excluded.session_id(&session.id));
        let expired = if expires {
            sessions::expired(&files, &local, now)
        } else {
            BTreeSet::new()
        };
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
        let plan = Self {
            checkouts,
            placements,
            expired,
            now,
        };
        let run = Run {
            workspace,
            author: &config.email,
            manifest,
            excluded,
            removals: database.removals(&config.email)?,
        };
        Ok((plan, run))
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
    pub(crate) fn record(&mut self, outcome: WriteOutcome) {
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
        self.kept += result.kept;
        self.deleted += result.deleted;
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
    /// Nothing of this project syncs, on any device.
    pub excluded: bool,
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
            excluded: false,
        })
        .collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(projects)
}

pub fn remote_projects(config: &Config) -> Result<Vec<HistoryProject>> {
    let (config, mut db) = connected_database(config)?;
    let mut excluded = db.excluded_projects(&config.email)?;
    let mut projects = db
        .projects(&config.email)?
        .into_iter()
        .map(|(author, key, name, visibility, count)| {
            let owned = author == config.email;
            Ok(HistoryProject {
                excluded: owned && excluded.remove(&key).is_some(),
                key,
                name,
                sessions: usize::try_from(count)?,
                visibility: crate::model::parse_visibility(&visibility)?,
                shared_by: (!owned).then_some(author),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    // List excluded projects without archived sessions too, to change them back.
    projects.extend(excluded.into_iter().map(|(key, name)| HistoryProject {
        key,
        name,
        sessions: 0,
        visibility: Visibility::Private,
        shared_by: None,
        excluded: true,
    }));
    Ok(projects)
}

/// Stop or resume syncing a project on every device. Archived data stays.
pub fn set_project_excluded(
    config: &Config,
    project: &HistoryProject,
    excluded: bool,
) -> Result<()> {
    if project.shared_by.is_some() {
        bail!("Only your own projects can be excluded");
    }
    let _lock = sync_lock()?;
    let (config, mut db) = connected_database(config)?;
    db.transaction(|db| {
        db.set_project_excluded(&config.email, &project.key, &project.name, excluded)
    })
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
    collect_skills(&workspace, workspace.global(), &mut skills)?;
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
        resource.verify()?;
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

/// Local instruction, memory or configuration files: the global ones, then each
/// known project's files.
pub fn list_documents(kind: ResourceKind) -> Result<Vec<DocumentSetView>> {
    let workspace = Workspace::new()?;
    let mut contexts = vec![workspace.global()];
    match kind {
        ResourceKind::Config => {}
        ResourceKind::Memory => {
            contexts.extend(workspace.memory_contexts(&workspace.checkouts()?));
        }
        _ => {
            let checkouts = workspace.checkouts()?;
            contexts.extend(checkouts.into_iter().map(|checkout| checkout.context));
        }
    }
    let mut sets = Vec::new();
    for context in contexts {
        let files = workspace
            .discover(&context, kind.into())?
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
        sets.push(DocumentSetView {
            kind,
            id: format!("{}:{}", context.scope, context.project_root.display()),
            name: document_set_name(&context),
            scope: context.scope,
            project_key: context.project_key.clone(),
            project_path: project.then(|| context.project_root.display().to_string()),
            author_email: None,
            visibility: Visibility::Private,
            sync_version: 0,
            files: sorted_documents(files),
            missing_plugins: match kind {
                ResourceKind::Config => workspace.configuration.missing_plugins(),
                _ => Vec::new(),
            },
        });
    }
    Ok(sets)
}

/// Archived files of one kind grouped by author and scope. Projects are named
/// after a local checkout or the name recorded with their sessions.
pub fn list_remote_documents(config: &Config, kind: ResourceKind) -> Result<Vec<DocumentSetView>> {
    let workspace = Workspace::new()?;
    let (config, mut database) = connected_database(config)?;
    let mut names = BTreeMap::new();
    for (_, key, name, _, _) in database.projects(&config.email)? {
        names.entry(key).or_insert(name);
    }
    for root in workspace.roots()? {
        let context = project::context(Scope::Project, Some(&root), None)?;
        names.insert(context.project_key.clone(), document_set_name(&context));
    }
    let mut sets = BTreeMap::new();
    for stored in database.documents(&config.email, kind)? {
        let resource = stored.resource;
        resource.verify()?;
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
        let set = sets.entry(key.clone()).or_insert_with(|| DocumentSetView {
            kind,
            id: key,
            name,
            scope: stored.scope,
            project_key: stored.project_key,
            project_path: None,
            author_email: Some(resource.author_email),
            visibility: resource.visibility,
            sync_version: resource.sync_version,
            files: Vec::new(),
            missing_plugins: Vec::new(),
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
            set.files = sorted_documents(set.files);
            set
        })
        .collect())
}

/// Remove the user's archived files of one kind and scope. Local files stay;
/// sync skips them until they are edited after the removal.
pub fn remove_remote_documents(config: &Config, set: &DocumentSetView) -> Result<usize> {
    let _lock = sync_lock()?;
    let (config, mut db) = connected_database(config)?;
    if set.author_email.as_deref() != Some(config.email.as_str()) {
        bail!("Only the author can remove these files from the archive");
    }
    db.transaction(|db| {
        db.remove_documents(
            &config.email,
            set.kind,
            set.scope,
            &set.project_key,
            SystemTime::now(),
        )
    })
}

/// Older copies kept for one set of files, or for the transcripts of a project.
#[derive(Clone, Debug)]
pub enum VersionsOf {
    /// `path` limits the list to one file.
    Documents {
        kind: ResourceKind,
        scope: Scope,
        project_key: String,
        path: Option<String>,
    },
    Sessions {
        project_key: String,
    },
}

/// Newest first.
pub fn list_versions(config: &Config, wanted: &VersionsOf) -> Result<Vec<FileVersion>> {
    let (config, mut db) = connected_database(config)?;
    match wanted {
        VersionsOf::Documents {
            kind,
            scope,
            project_key,
            path,
        } => {
            let key = match scope {
                Scope::Global => "",
                Scope::Project => project_key,
            };
            let mut versions = db.versions(&config.email, *kind, *scope, key)?;
            versions.retain(|version| path.as_ref().is_none_or(|path| version.file.path == *path));
            Ok(versions)
        }
        VersionsOf::Sessions { project_key } => {
            let mut sessions = BTreeSet::from_iter(indexed_sessions(project_key)?);
            sessions.extend(
                db.session_files(&config.email)?
                    .iter()
                    .filter(|file| file.project_key == *project_key)
                    .filter_map(|file| session_id(&file.path).map(str::to_owned)),
            );
            let kind = ResourceKind::Histories;
            let mut versions = db.versions(&config.email, kind, Scope::Global, "")?;
            versions.retain(|version| {
                session_id(&version.file.path).is_some_and(|id| sessions.contains(id))
            });
            Ok(versions)
        }
    }
}

/// Make an older copy the current one on every device, in the same transaction
/// as the sync that writes it to disk. The copy it replaces is kept.
pub fn restore_version(config: &Config, version: &FileVersion) -> Result<SyncResult> {
    recorded(config, |db, author| {
        let content = db.version_content(author, &version.id)?;
        let file = &version.file;
        // A project and the global archive hold a transcript under paths that
        // differ only in the folder.
        let mut targets = BTreeSet::from([(file.project_key.clone(), file.path.clone())]);
        if file.kind == ResourceKind::Histories {
            let key = history_key(&file.path);
            targets = db
                .session_files(author)?
                .into_iter()
                .filter(|stored| history_key(&stored.path) == key)
                .map(|stored| (stored.project_key, stored.path))
                .collect();
            if targets.is_empty() {
                bail!("This session is no longer in the archive");
            }
        }
        let excluded = db.excluded_projects(author)?;
        if targets.iter().any(|(key, _)| excluded.contains_key(key)) {
            bail!("This project never syncs, so an old copy cannot be restored");
        }
        for (project_key, path) in targets {
            let context = SyncContext {
                scope: if project_key.is_empty() {
                    Scope::Global
                } else {
                    Scope::Project
                },
                project_root: PathBuf::new(),
                project_key,
            };
            let target = FileId {
                path,
                ..file.clone()
            };
            documents::restore(db, author, &context, &target, content.clone())?;
        }
        Ok(())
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

fn document_set_name(context: &SyncContext) -> String {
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
fn sorted_documents(mut files: Vec<SkillFileView>) -> Vec<SkillFileView> {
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

/// One explicit push, pull or project sync, with the state a full sync uses.
fn with_run<T>(
    config: &Config,
    scope: Scope,
    project_root: Option<&str>,
    project_key: Option<&str>,
    kind: ResourceKind,
    task: impl FnOnce(&mut Run<'_>, &SessionPlan, &mut Database, &SyncContext) -> Result<T>,
) -> Result<(T, SessionPlan, Workspace)> {
    let mut context = requested_context(scope, project_root, project_key)?;
    let _lock = sync_lock()?;
    let workspace = Workspace::new()?;
    if kind == ResourceKind::Memory {
        context.project_root = project::main_checkout(&context.project_root);
        if !workspace
            .claude
            .uses_memory_directory(&context.project_root)
        {
            bail!("Memory of this project is kept in a custom location and does not sync");
        }
    }
    let checkouts = workspace.checkouts()?;
    let (config, mut database) = connected_database(config)?;
    let (value, plan, manifest) = database.transaction(|database| {
        // Pushing a skill or a note is no reason to clean up sessions.
        let expires = kind == ResourceKind::Histories;
        let (plan, mut run) =
            SessionPlan::prepare(&workspace, &config, &checkouts, database, expires)?;
        run.refuse_excluded(&context)?;
        let value = task(&mut run, &plan, database, &context)?;
        Ok((value, plan, run.manifest))
    })?;
    manifest.save()?;
    Ok((value, plan, workspace))
}

pub fn push(config: &Config, request: PushRequest) -> Result<SyncResult> {
    let kind = sync_kind(&request.resource)?;
    validate_skill_selection(kind, request.skill_name.as_deref())?;
    let (result, ..) = with_run(
        config,
        request.scope,
        request.project_root.as_deref(),
        request.project_key.as_deref(),
        kind,
        |run, _, database, context| {
            let mut result = SyncResult::default();
            let mut local = run.workspace.discover(context, kind.into())?;
            filter_local_skill(&mut local, request.skill_name.as_deref())?;
            let mut local = latest_local(local);
            local.retain(|_, file| !run.excluded.session(&file.path));
            let previous = if kind == ResourceKind::Histories {
                BTreeMap::new()
            } else {
                let rows =
                    database.pull(run.author, run.author, context, Some(kind), Rows::Index)?;
                latest_remote(rows)
            };
            if is_document(kind) {
                for (key, file) in &local {
                    run.upload(database, context, file, previous.get(key), &mut result)?;
                }
                return Ok(result);
            }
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
            result.uploaded += database.push_with_visibility(run.author, context, &uploads)?;
            Ok(result)
        },
    )?;
    Ok(result)
}

pub fn pull(config: &Config, request: PullRequest) -> Result<SyncResult> {
    let kind = sync_kind(&request.resource)?;
    validate_skill_selection(kind, request.skill_name.as_deref())?;
    let (result, ..) = with_run(
        config,
        request.scope,
        request.project_root.as_deref(),
        request.project_key.as_deref(),
        kind,
        |run, _, database, context| {
            let author = request.author.as_deref().unwrap_or(run.author);
            let mut result = SyncResult::default();
            let mut remote = database.pull(run.author, author, context, Some(kind), Rows::Full)?;
            filter_remote_skill(&mut remote, request.skill_name.as_deref())?;
            remote.retain(|row| !run.excluded.session(&row.path));
            let archived = remote.len();
            remote.retain(|row| !run.workspace.tracked_by_git(context, row.kind, &row.path));
            if remote.is_empty() && archived > 0 {
                bail!("Git tracks these files in this checkout; pull them with Git instead");
            }
            let local = latest_local(run.workspace.discover(context, kind.into())?);
            let latest = latest_remote(remote);
            if !request.overwrite {
                result.conflicts += latest
                    .iter()
                    .filter(|(key, row)| {
                        local
                            .get(*key)
                            .is_some_and(|file| file.sha256() != row.sha256)
                    })
                    .count();
                if result.conflicts > 0 {
                    return Ok(result);
                }
            }
            for (key, resource) in latest {
                if is_document(kind) {
                    run.download(database, context, &resource, local.get(&key), &mut result)?;
                } else {
                    resource.verify()?;
                    result.record(run.workspace.write(context, &resource)?);
                }
            }
            if kind == ResourceKind::Histories {
                clear_session_cache();
            }
            Ok(result)
        },
    )?;
    Ok(result)
}

pub fn sync_history(config: &Config, request: HistorySyncRequest) -> Result<SyncResult> {
    let kind = ResourceKind::Histories;
    let (mut result, plan, workspace) = with_run(
        config,
        Scope::Project,
        Some(&request.project_root),
        request.project_key.as_deref(),
        kind,
        |run, _, database, context| sync_context(run, database, context, kind),
    )?;
    plan.apply(&workspace, &mut result)?;
    Ok(result)
}

/// Sync everything in both directions and remember when it last worked.
pub fn sync_all(config: &Config) -> Result<SyncResult> {
    recorded(config, |_, _| Ok(()))
}

fn recorded(
    config: &Config,
    first: impl FnOnce(&mut Database, &str) -> Result<()>,
) -> Result<SyncResult> {
    let result = sync_everything(config, first).and_then(|(mut total, found_projects)| {
        if found_projects {
            // On a new device the sessions that just arrived name the projects.
            // Sync their other files now instead of hours later.
            let (rest, _) = sync_everything(config, |_, _| Ok(()))?;
            let unchanged = rest.unchanged;
            total.add(rest);
            total.unchanged = unchanged;
        }
        Ok(total)
    });
    let cancelled = crate::operation::check().is_err();
    if !cancelled {
        // The outcome matters more than the note about it.
        let _ = schedule::record(&config.database_url, result.as_ref().err());
    }
    result
}

/// `first` changes the archive in the transaction of the sync that follows it.
/// Also returns whether this sync brought in projects that it did not know.
fn sync_everything(
    config: &Config,
    first: impl FnOnce(&mut Database, &str) -> Result<()>,
) -> Result<(SyncResult, bool)> {
    let _lock = sync_lock()?;
    let workspace = Workspace::new()?;
    let known = workspace.roots()?;
    let checkouts = workspace.checkouts()?;
    let (config, mut database) = connected_database(config)?;
    let (plan, mut total, manifest) = database.transaction(|database| {
        first(database, &config.email)?;
        let (plan, mut run) =
            SessionPlan::prepare(&workspace, &config, &checkouts, database, true)?;
        let mut total = SyncResult::default();
        let synced = |context: &SyncContext| !run.excluded.project(&context.project_key);
        let memories = workspace.memory_contexts(&checkouts);
        let work: Vec<_> = checkouts
            .iter()
            .filter(|checkout| synced(&checkout.context) && synced(&checkout.main))
            .flat_map(|checkout| {
                [
                    ResourceKind::Skills,
                    ResourceKind::Instructions,
                    ResourceKind::Histories,
                ]
                .map(|kind| (checkout.context.clone(), kind))
            })
            .chain(
                memories
                    .into_iter()
                    .filter(synced)
                    .map(|context| (context, ResourceKind::Memory)),
            )
            .chain(
                [
                    ResourceKind::Skills,
                    ResourceKind::Instructions,
                    ResourceKind::Config,
                    ResourceKind::Histories,
                ]
                .map(|kind| (workspace.global(), kind)),
            )
            .collect();
        for (context, kind) in work {
            let result = if is_document(kind) {
                run.sync(database, &context, kind)
            } else {
                sync_context(&mut run, database, &context, kind)
            };
            total.add(result.with_context(|| {
                format!(
                    "sync failed for {} {} ({kind})",
                    context.scope,
                    context.project_root.display()
                )
            })?);
        }
        Ok((plan, total, run.manifest))
    })?;
    manifest.save()?;
    plan.apply(&workspace, &mut total)?;
    let found_projects = total.written > 0 && !workspace.roots()?.is_subset(&known);
    Ok((total, found_projects))
}

/// Sync skills or sessions: the newest copy of each file wins.
fn sync_context(
    run: &mut Run<'_>,
    database: &mut Database,
    context: &SyncContext,
    kind: ResourceKind,
) -> Result<SyncResult> {
    let mut result = SyncResult::default();
    let workspace = run.workspace;
    let mut local = latest_local(workspace.discover(context, kind.into())?);
    let mut listed = database.pull(run.author, run.author, context, Some(kind), Rows::Index)?;
    listed.retain(|row| !workspace.tracked_by_git(context, row.kind, &row.path));
    if kind == ResourceKind::Skills && context.scope == Scope::Global {
        let managed: Vec<_> = listed
            .extract_if(.., |row| is_managed_skill_path(&row.path))
            .map(|row| (context.scope, String::new(), row.path))
            .collect();
        database.delete_files(run.author, ResourceKind::Skills, &managed)?;
    }
    local.retain(|_, file| !run.excluded.session(&file.path));
    listed.retain(|row| !run.excluded.session(&row.path));
    let mut remote = latest_remote(listed);
    skip_removed(&mut local, &remote, &run.removals, context);
    if kind == ResourceKind::Histories {
        for (key, row) in &remote {
            if !local.contains_key(key)
                && let Some(existing) = workspace.claude.existing_history(context, row)?
            {
                local.insert(key.clone(), existing);
            }
        }
        merge_prompt_history(run, database, context, &mut local, &mut remote, &mut result)?;
    }
    let mut uploads = Vec::new();
    for (key, resource) in &mut local {
        let previous = remote.get(key);
        if history_direction(Some(resource), previous) == HistoryDirection::Upload {
            let visibility = previous.map_or(Visibility::Private, |row| {
                resource.path.clone_from(&row.path);
                row.visibility
            });
            if let Some(row) = previous
                && kind == ResourceKind::Histories
                && !extends(&resource.content, row)
            {
                let row = database.fetch(run.author, context, row)?;
                row.verify()?;
                keep_lost_lines(run, database, &row.path, &row.content, &resource.content)
                    .map(|kept| result.kept += kept)?;
            }
            uploads.push((&*resource, visibility));
        }
    }
    result.uploaded += database.push_with_visibility(run.author, context, &uploads)?;
    for (key, resource) in &remote {
        let direction = history_direction(local.get(key), Some(resource));
        match direction {
            HistoryDirection::Upload => {}
            HistoryDirection::Unchanged => result.unchanged += 1,
            HistoryDirection::Download => {
                let resource = database.fetch(run.author, context, resource)?;
                resource.verify()?;
                if let Some(file) = local.get(key)
                    && kind == ResourceKind::Histories
                {
                    let (path, winner) = (&resource.path, &resource.content);
                    result.kept += keep_lost_lines(run, database, path, &file.content, winner)?;
                }
                result.record(workspace.write(context, &resource)?);
            }
        }
    }
    if kind == ResourceKind::Histories {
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
            database.record_project(run.author, &context.project_key, &name)?;
            if !paths.is_empty() {
                save_project_sessions(&context.project_key, paths)?;
            }
        }
        if result.written > 0 || result.metadata_updated > 0 {
            clear_session_cache();
        }
    }
    Ok(result)
}

/// Whether `content` only adds to an archived file, judged without a download.
fn extends(content: &[u8], row: &RemoteResource) -> bool {
    usize::try_from(row.size)
        .ok()
        .and_then(|size| content.get(..size))
        .is_some_and(|start| sha256(start) == row.sha256)
}

/// A session continued on two devices has two endings and only one of them can
/// win. Keep the other when it holds lines the winner lacks.
fn keep_lost_lines(
    run: &Run<'_>,
    database: &mut Database,
    path: &str,
    loser: &[u8],
    winner: &[u8],
) -> Result<usize> {
    if !merge::loses_lines(loser, winner) {
        return Ok(0);
    }
    let file = FileId {
        kind: ResourceKind::Histories,
        scope: Scope::Global,
        project_key: String::new(),
        path: path.to_owned(),
    };
    // The project and the global archive hold the same transcript.
    Ok(usize::from(
        database.save_version(run.author, &file, loser)?,
    ))
}

fn is_document(kind: ResourceKind) -> bool {
    match kind {
        ResourceKind::Instructions | ResourceKind::Memory | ResourceKind::Config => true,
        ResourceKind::Skills | ResourceKind::Histories => false,
    }
}

/// Combine the prompts of both copies when they differ. Every device appends to
/// this file, so keeping only the newest copy would lose the others' prompts.
/// Prompts of excluded projects stay in the local file only.
fn merge_prompt_history(
    run: &Run<'_>,
    database: &mut Database,
    context: &SyncContext,
    local: &mut ResourceMap<LocalResource>,
    remote: &mut ResourceMap<RemoteResource>,
    result: &mut SyncResult,
) -> Result<()> {
    let key = resource_key(ResourceKind::Histories, PROMPT_HISTORY);
    let Some(mine) = local.get_mut(&key) else {
        return Ok(());
    };
    let Some(theirs) = remote.get(&key) else {
        mine.content = run.excluded.shared_prompts(&mine.content);
        return Ok(());
    };
    if mine.sha256() == theirs.sha256 {
        return Ok(());
    }
    let theirs = database.fetch(run.author, context, theirs)?;
    theirs.verify()?;
    // Read the file again: open sessions keep appending to it.
    let current = fs::read(&mine.source)
        .with_context(|| format!("could not read {}", mine.source.display()))?;
    let merged = merge::prompts(&current, &theirs.content);
    let shared = merge::prompts(&run.excluded.shared_prompts(&current), &theirs.content);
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
        result.record(run.workspace.write(context, &resource)?);
    }
    if shared != theirs.content {
        let resource = LocalResource {
            content: shared,
            modified_at,
            ..mine.clone()
        };
        result.uploaded += database.push_with_visibility(
            run.author,
            context,
            &[(&resource, Visibility::Private)],
        )?;
    }
    local.remove(&key);
    remote.remove(&key);
    Ok(())
}

type ResourceMap<T> = BTreeMap<(&'static str, String), T>;

/// The removal a local file falls under: its skill or session.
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
        // Documents compare each file with its last shared copy instead.
        _ => None,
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
        ResourceKind::Histories => history_key(path),
        _ => path.to_owned(),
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

fn validate_skill_selection(kind: ResourceKind, requested_name: Option<&str>) -> Result<()> {
    let Some(name) = requested_name else {
        return Ok(());
    };
    if kind != ResourceKind::Skills {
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

fn sync_kind(value: &str) -> Result<ResourceKind> {
    match value {
        "history" => Ok(ResourceKind::Histories),
        _ => value.parse(),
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
            size: content.len() as u64,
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
        let global = SyncContext {
            scope: Scope::Global,
            project_root: "/claude".into(),
            project_key: String::new(),
        };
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
    fn unknown_resource_types_are_refused() {
        assert_eq!(sync_kind("memory").unwrap(), ResourceKind::Memory);
        assert_eq!(sync_kind("history").unwrap(), ResourceKind::Histories);
        assert!(sync_kind("all").is_err());
        assert!(sync_kind("tools").is_err());
    }

    #[test]
    fn a_transcript_that_only_grew_needs_no_old_copy() {
        let mut row = remote_history(b"1\n2\n", None);
        assert!(extends(b"1\n2\n3\n", &row));
        assert!(!extends(b"1\nx\n3\n", &row));
        assert!(!extends(b"1\n", &row));
        row.size = u64::MAX;
        assert!(!extends(b"1\n", &row));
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
        assert!(validate_skill_selection(ResourceKind::Skills, Some("../secret")).is_err());
        assert!(validate_skill_selection(ResourceKind::Histories, Some("skill")).is_err());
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
