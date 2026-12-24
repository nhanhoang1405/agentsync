//! SQL backend routing shared by the TUI and noninteractive commands.
mod libsql;
mod portable;
mod postgres;
mod url;
mod value;
mod versions;

use crate::model::{
    LocalResource, RemoteResource, ResourceKind, ResourceSummary, Rows, Scope, StoredResource,
    SyncContext, Visibility, session_id, sha256, skill_name,
};
use anyhow::{Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
pub use url::{normalize_database_url, validate_database_url};
use value::{Value, next};
pub use versions::{FileId, FileVersion};

pub struct ListFilter<'a> {
    pub viewer_email: &'a str,
    pub scope: Option<Scope>,
    pub kind: Option<ResourceKind>,
    pub project_key: Option<&'a str>,
    pub visibility: Option<Visibility>,
    pub author: Option<&'a str>,
}

/// Marks a connection that needs a CA certificate before TLS can be trusted.
#[derive(Debug)]
pub struct CertificateRequired;

impl std::fmt::Display for CertificateRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "the server's TLS certificate is not trusted; provide the path to a PEM CA certificate (in the TUI, or with AGENTSYNC_TLS_CA_CERT)",
        )
    }
}

/// True when a connection error can be fixed by supplying a CA certificate.
pub fn certificate_required(error: &anyhow::Error) -> bool {
    error.downcast_ref::<CertificateRequired>().is_some()
}

fn untrusted_certificate(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_lowercase();
    [
        "unknownissuer",
        "unknown issuer",
        "causedasendentity",
        "self signed certificate",
        "self-signed certificate",
        "unable to get local issuer",
        "certificate verify failed",
        "ca certificate",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// The `agent` column of every row this version reads and writes.
const AGENT: &str = "claude";
/// The label earlier versions gave to skills and instruction files.
const LEGACY_AGENT: &str = "codex";
/// Version of the SQLite, MySQL and libSQL schema. An older app refuses a newer
/// archive instead of misreading it.
const SCHEMA_VERSION: i64 = 2;
const SQLITE_SCHEMA: &str = include_str!("../migrations/sqlite/0001_initial.sql");
const HISTORY_PROJECTS: &str = include_str!("db/history_projects.sql");
pub type ProjectRow = (String, String, String, String, i64);
/// Where a stored file lives: scope, project key and archive path.
pub type ResourceLocation = (Scope, String, String);
/// A stored transcript or companion file and when its session was last active there.
#[derive(Clone, Debug)]
pub struct SessionFile {
    pub scope: Scope,
    pub project_key: String,
    pub path: String,
    pub active_at: SystemTime,
}
/// A session file row: scope, project key, archive path and time in microseconds.
pub type SessionFileRow = (Scope, String, String, i64);
/// A stored removal: kind, project key, name and removal time in microseconds.
pub type RemovalRow = (String, String, String, i64);

/// A skill or session its author removed from the archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removal {
    pub kind: ResourceKind,
    /// The skill's project key (empty for global skills); empty for sessions.
    pub project_key: String,
    /// The skill name or Claude session id.
    pub name: String,
    pub removed_at: SystemTime,
}

/// The pull statement shared by the backends with `?` placeholders. SQLite reads
/// through the content to reach the columns stored after it, so the path is
/// compared before the visibility.
fn pull_query(rows: Rows<'_>) -> String {
    let content = match rows {
        Rows::Index => "NULL",
        Rows::Full | Rows::File(_) => "content",
    };
    format!(
        "SELECT kind,path,{content},content_sha256,visibility,author_email,source_modified_at,sync_version,length(content) FROM agentsync_resources WHERE agent=? AND scope=? AND project_key=? AND (? IS NULL OR kind=?) AND author_email=? AND (? IS NULL OR path=?) AND (visibility='public' OR author_email=?) ORDER BY kind,path"
    )
}

/// Primary key of a row in the backends without a composite unique index.
fn resource_key(author: &str, kind: &str, scope: &str, key: &str, path: &str) -> Result<String> {
    Ok(sha256(&serde_json::to_vec(&(
        author, AGENT, kind, scope, key, path,
    ))?))
}

/// Rows left from the time AgentSync also synced Codex.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexData {
    /// Number of files per kind.
    pub files: BTreeMap<String, usize>,
    pub bytes: u64,
}

/// The name a removed file is recorded under. The column is limited, so longer
/// paths are recorded by their digest.
pub(crate) fn removal_name(path: &str) -> String {
    if path.len() <= 200 {
        path.to_owned()
    } else {
        sha256(path.as_bytes())
    }
}

fn from_micros(micros: i64) -> Result<SystemTime> {
    let micros = u64::try_from(micros).context("invalid stored time")?;
    Ok(UNIX_EPOCH + std::time::Duration::from_micros(micros))
}

fn micros(time: SystemTime) -> Result<i64> {
    Ok(i64::try_from(time.duration_since(UNIX_EPOCH)?.as_micros())?)
}

pub struct Database {
    backend: Backend,
    bulk: bool,
}
enum Backend {
    Postgres(postgres::PostgresDatabase),
    Portable(portable::PortableDatabase),
    Libsql(libsql::LibsqlDatabase),
}

macro_rules! dispatch {
    ($self:ident, $method:ident $(, $arg:expr)*) => {
        match &mut $self.backend {
            Backend::Postgres(db) => db.$method($($arg),*),
            Backend::Portable(db) => db.$method($($arg),*),
            Backend::Libsql(db) => db.$method($($arg),*),
        }
    };
}
impl Database {
    pub fn connect(url: &str, tls_ca_cert: Option<&Path>) -> Result<Self> {
        validate_database_url(url)?;
        let backend = if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            postgres::PostgresDatabase::connect(url, tls_ca_cert).map(Backend::Postgres)
        } else if url::is_libsql_url(url) {
            return Ok(Self {
                backend: Backend::Libsql(libsql::LibsqlDatabase::connect(url)?),
                bulk: false,
            });
        } else {
            portable::PortableDatabase::connect(url, tls_ca_cert).map(Backend::Portable)
        };
        // Postgres and MySQL accept a private CA; ask for one when trust fails.
        let backend = backend.map_err(|error| {
            if untrusted_certificate(&error) {
                error.context(CertificateRequired)
            } else {
                error
            }
        })?;
        Ok(Self {
            backend,
            bulk: false,
        })
    }
    pub(crate) fn transaction<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        dispatch!(self, begin_sync)?;
        self.bulk = true;
        let result = crate::operation::journal(|| {
            let value = f(self)?;
            crate::operation::finish()?;
            dispatch!(self, command, "COMMIT")?;
            Ok(value)
        });
        self.bulk = false;
        match result {
            Err(error) => match dispatch!(self, command, "ROLLBACK") {
                Ok(()) => Err(error),
                Err(rollback) => {
                    Err(error.context(format!("Database rollback also failed ({rollback:#})")))
                }
            },
            ok => ok,
        }
    }
    pub(crate) fn record_project(&mut self, author: &str, key: &str, name: &str) -> Result<()> {
        dispatch!(self, record_project, author, key, name)
    }
    pub fn projects(&mut self, viewer: &str) -> Result<Vec<ProjectRow>> {
        dispatch!(self, projects, viewer)
    }
    pub fn set_project_public(&mut self, author: &str, key: &str, public: bool) -> Result<()> {
        dispatch!(self, set_project_public, author, key, public)
    }
    pub fn migrate(&mut self) -> Result<()> {
        dispatch!(self, migrate)?;
        // The Postgres migration renames in SQL; other keys include the label.
        if !matches!(self.backend, Backend::Postgres(_)) {
            self.upgrade_schema()?;
            self.rename_legacy_rows()?;
        }
        Ok(())
    }
    /// Run a statement with `?` placeholders. Returns the number of rows changed.
    fn execute(&mut self, sql: &str, values: &[Value]) -> Result<u64> {
        dispatch!(self, execute, sql, values)
    }
    fn query(&mut self, sql: &str, values: &[Value]) -> Result<Vec<std::vec::IntoIter<Value>>> {
        Ok(dispatch!(self, query, sql, values)?
            .into_iter()
            .map(Vec::into_iter)
            .collect())
    }
    /// Move skills and project instructions to the current label, keeping the
    /// newest copy when an older version uploaded files again after the rename.
    fn rename_legacy_rows(&mut self) -> Result<()> {
        let select = "SELECT resource_key,author_email,kind,scope,project_key,path FROM agentsync_resources WHERE agent=? AND ((kind='skills' AND (path LIKE 'skills/%' OR path LIKE '.claude/skills/%')) OR (kind='instructions' AND scope='project'))";
        if self.query(select, &[LEGACY_AGENT.into()])?.is_empty() {
            return Ok(());
        }
        // Not `transaction`: that one ends the operation it belongs to, and a
        // sync still follows the migration.
        self.begin()?;
        let renamed = self.rename_rows(select);
        self.end(renamed)
    }
    fn begin(&mut self) -> Result<()> {
        dispatch!(self, begin_sync)
    }
    /// Commit a migration, or roll it back when it failed.
    fn end(&mut self, result: Result<()>) -> Result<()> {
        let command = if result.is_ok() { "COMMIT" } else { "ROLLBACK" };
        dispatch!(self, command, command)?;
        result
    }
    fn rename_rows(&mut self, select: &str) -> Result<()> {
        for mut row in self.query(select, &[LEGACY_AGENT.into()])? {
            let old = next(&mut row);
            let [author, kind, scope, key, path] = [(); 5].map(|()| next(&mut row).text());
            let new: Value = resource_key(&author?, &kind?, &scope?, &key?, &path?)?
                .as_str()
                .into();
            // MySQL reads the table it changes only through a derived table.
            self.execute("DELETE FROM agentsync_resources WHERE resource_key=? AND COALESCE(source_modified_at,updated_at) < (SELECT time FROM (SELECT COALESCE(source_modified_at,updated_at) AS time FROM agentsync_resources WHERE resource_key=? LIMIT 1) legacy)", &[new.clone(), old.clone()])?;
            self.execute("UPDATE agentsync_resources SET agent=?,resource_key=? WHERE resource_key=? AND NOT EXISTS (SELECT 1 FROM (SELECT resource_key FROM agentsync_resources WHERE resource_key=? LIMIT 1) taken)", &[AGENT.into(), new.clone(), old.clone(), new])?;
            self.execute(
                "DELETE FROM agentsync_resources WHERE resource_key=?",
                &[old],
            )?;
        }
        Ok(())
    }
    /// What `author` still stores from Codex.
    pub fn codex_data(&mut self, author: &str) -> Result<CodexData> {
        let mut data = CodexData::default();
        for mut row in self.query(
            "SELECT kind,length(content) FROM agentsync_resources WHERE agent=? AND author_email=?",
            &[LEGACY_AGENT.into(), author.into()],
        )? {
            *data.files.entry(next(&mut row).text()?).or_default() += 1;
            data.bytes += u64::try_from(next(&mut row).int()?)?;
        }
        Ok(data)
    }
    /// Permanently delete everything `codex_data` reports.
    pub fn remove_codex_data(&mut self, author: &str) -> Result<u64> {
        self.execute(
            "DELETE FROM agentsync_resources WHERE agent=? AND author_email=?",
            &[LEGACY_AGENT.into(), author.into()],
        )
    }
    pub fn author_identity(&mut self) -> Result<String> {
        dispatch!(self, author_identity)
    }
    pub fn register_user(&mut self, email: &str) -> Result<()> {
        dispatch!(self, register_user, email)
    }
    pub fn ping(&mut self) -> Result<String> {
        dispatch!(self, ping)
    }
    pub fn push(
        &mut self,
        author: &str,
        context: &SyncContext,
        visibility: Visibility,
        resources: &[LocalResource],
    ) -> Result<usize> {
        let uploads = resources
            .iter()
            .map(|resource| (resource, visibility))
            .collect::<Vec<_>>();
        self.push_with_visibility(author, context, &uploads)
    }
    pub fn push_with_visibility(
        &mut self,
        author: &str,
        context: &SyncContext,
        resources: &[(&LocalResource, Visibility)],
    ) -> Result<usize> {
        if self.bulk {
            return dispatch!(self, write_batch, author, context, resources);
        }
        dispatch!(self, push_with_visibility, author, context, resources)
    }
    pub fn pull(
        &mut self,
        viewer: &str,
        author: &str,
        context: &SyncContext,
        kind: Option<ResourceKind>,
        rows: Rows<'_>,
    ) -> Result<Vec<RemoteResource>> {
        dispatch!(self, pull, viewer, author, context, kind, rows)
    }
    /// Download the content of a file listed by an index pull.
    pub fn fetch(
        &mut self,
        author: &str,
        context: &SyncContext,
        listed: &RemoteResource,
    ) -> Result<RemoteResource> {
        self.pull(
            author,
            author,
            context,
            Some(listed.kind),
            Rows::File(&listed.path),
        )?
        .pop()
        .with_context(|| format!("{} disappeared from the archive", listed.path))
    }
    /// Delete files without recording a removal.
    pub fn delete_files(
        &mut self,
        author: &str,
        kind: ResourceKind,
        rows: &[ResourceLocation],
    ) -> Result<usize> {
        dispatch!(self, delete_resources, author, kind, rows)
    }
    /// Every skill file visible to `viewer`.
    pub fn skills(&mut self, viewer: &str) -> Result<Vec<StoredResource>> {
        dispatch!(self, resources, viewer, ResourceKind::Skills)
    }
    /// Every file of one kind visible to `viewer`.
    pub fn documents(&mut self, viewer: &str, kind: ResourceKind) -> Result<Vec<StoredResource>> {
        dispatch!(self, resources, viewer, kind)
    }
    /// Delete the files of one kind in one of `author`'s scopes with their older
    /// copies and record each removal. Returns the number of files deleted.
    pub fn remove_documents(
        &mut self,
        author: &str,
        kind: ResourceKind,
        scope: Scope,
        project_key: &str,
        removed_at: SystemTime,
    ) -> Result<usize> {
        let rows: Vec<_> = dispatch!(self, resource_paths, author, kind)?
            .into_iter()
            .filter(|(row_scope, key, _)| *row_scope == scope && key == project_key)
            .collect();
        let deleted = dispatch!(self, delete_resources, author, kind, &rows)?;
        self.delete_versions(author, kind, scope, project_key, |_| true)?;
        for (_, key, path) in &rows {
            self.record_removal(author, kind, key, &removal_name(path), removed_at)?;
        }
        Ok(deleted)
    }
    /// Remember that a file left the archive on purpose.
    pub fn record_removal(
        &mut self,
        author: &str,
        kind: ResourceKind,
        project_key: &str,
        name: &str,
        removed_at: SystemTime,
    ) -> Result<()> {
        let names = [(project_key.to_owned(), name.to_owned())];
        dispatch!(
            self,
            record_removals,
            author,
            kind,
            &names,
            micros(removed_at)?
        )
    }
    pub fn list(&mut self, filter: ListFilter<'_>) -> Result<Vec<ResourceSummary>> {
        dispatch!(self, list, filter)
    }
    /// Delete every file and saved version of one of `author`'s skills and
    /// record the removal. Returns the number of files deleted.
    pub fn remove_skill(
        &mut self,
        author: &str,
        scope: Scope,
        project_key: &str,
        name: &str,
        removed_at: SystemTime,
    ) -> Result<usize> {
        let rows: Vec<_> = dispatch!(self, resource_paths, author, ResourceKind::Skills)?
            .into_iter()
            .filter(|(row_scope, key, path)| {
                *row_scope == scope && key == project_key && skill_name(path) == Some(name)
            })
            .collect();
        let deleted = dispatch!(self, delete_resources, author, ResourceKind::Skills, &rows)?;
        dispatch!(
            self,
            delete_skill_versions,
            author,
            scope,
            project_key,
            name
        )?;
        let names = [(project_key.to_owned(), name.to_owned())];
        dispatch!(
            self,
            record_removals,
            author,
            ResourceKind::Skills,
            &names,
            micros(removed_at)?
        )?;
        Ok(deleted)
    }
    /// Delete one of `author`'s projects with all of its sessions, including
    /// their copies in the global archive and older copies, and record each session's removal.
    /// Returns the number of sessions removed.
    pub fn remove_project_sessions(
        &mut self,
        author: &str,
        project_key: &str,
        removed_at: SystemTime,
    ) -> Result<usize> {
        let stored = dispatch!(self, resource_paths, author, ResourceKind::Histories)?;
        let in_project =
            |(scope, key, _): &ResourceLocation| *scope == Scope::Project && key == project_key;
        let sessions: BTreeSet<String> = stored
            .iter()
            .filter(|row| in_project(row))
            .filter_map(|(_, _, path)| session_id(path).map(str::to_owned))
            .collect();
        let rows: Vec<_> = stored
            .into_iter()
            .filter(|row| {
                in_project(row) || session_id(&row.2).is_some_and(|id| sessions.contains(id))
            })
            .collect();
        dispatch!(
            self,
            delete_resources,
            author,
            ResourceKind::Histories,
            &rows
        )?;
        self.delete_session_versions(author, &sessions)?;
        dispatch!(self, forget_project, author, project_key)?;
        let names: Vec<_> = sessions
            .iter()
            .map(|id| (String::new(), id.clone()))
            .collect();
        dispatch!(
            self,
            record_removals,
            author,
            ResourceKind::Histories,
            &names,
            micros(removed_at)?
        )?;
        Ok(sessions.len())
    }
    /// Every history file `author` archived, without its content.
    pub fn session_files(&mut self, author: &str) -> Result<Vec<SessionFile>> {
        dispatch!(self, session_files, author)?
            .into_iter()
            .map(|(scope, project_key, path, active_at)| {
                Ok(SessionFile {
                    scope,
                    project_key,
                    path,
                    active_at: from_micros(active_at)?,
                })
            })
            .collect()
    }
    /// Delete `author`'s sessions from every project and the global archive and
    /// record their removal. Returns the number of files deleted.
    pub fn remove_sessions(
        &mut self,
        author: &str,
        sessions: &BTreeSet<String>,
        removed_at: SystemTime,
    ) -> Result<usize> {
        let kind = ResourceKind::Histories;
        let rows: Vec<_> = dispatch!(self, resource_paths, author, kind)?
            .into_iter()
            .filter(|(_, _, path)| session_id(path).is_some_and(|id| sessions.contains(id)))
            .collect();
        let deleted = dispatch!(self, delete_resources, author, kind, &rows)?;
        self.delete_session_versions(author, sessions)?;
        let names: Vec<_> = sessions
            .iter()
            .map(|id| (String::new(), id.clone()))
            .collect();
        dispatch!(
            self,
            record_removals,
            author,
            kind,
            &names,
            micros(removed_at)?
        )?;
        Ok(deleted)
    }
    fn delete_session_versions(&mut self, author: &str, sessions: &BTreeSet<String>) -> Result<()> {
        let kind = ResourceKind::Histories;
        self.delete_versions(author, kind, Scope::Global, "", |path| {
            session_id(path).is_some_and(|id| sessions.contains(id))
        })
    }
    #[cfg(test)]
    fn resource_paths_for_test(&mut self, author: &str) -> Result<Vec<ResourceLocation>> {
        dispatch!(self, resource_paths, author, ResourceKind::Histories)
    }
    pub fn removals(&mut self, author: &str) -> Result<Vec<Removal>> {
        dispatch!(self, removals, author)?
            .into_iter()
            .map(|(kind, project_key, name, removed_at)| {
                Ok(Removal {
                    kind: crate::model::parse_kind(&kind)?,
                    project_key,
                    name,
                    removed_at: from_micros(removed_at)?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod certificate_tests {
    use super::*;

    #[test]
    fn untrusted_server_certificates_ask_for_a_ca_file() {
        let error = anyhow::anyhow!("invalid peer certificate: UnknownIssuer")
            .context("could not connect to Postgres");
        assert!(untrusted_certificate(&error));
        assert!(!untrusted_certificate(&anyhow::anyhow!(
            "password authentication failed"
        )));
        assert!(certificate_required(&error.context(CertificateRequired)));

        let mut config = crate::config::Config::from_url("postgres://localhost/db".into());
        config.tls_ca_cert = Some("/agentsync-missing/ca.pem".into());
        assert!(config.missing_certificate().is_some());
        assert!(certificate_required(&config.validate().unwrap_err()));
        assert!(certificate_required(
            &config.connect_and_save().unwrap_err()
        ));
    }
}

#[cfg(test)]
mod transaction_tests {
    use super::*;
    use crate::operation::{Cancellation, before_write};
    use std::{fs, time::SystemTime};
    #[test]
    fn project_visibility_is_scoped_to_its_owner_and_project() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Database::connect(
            &format!("sqlite://{}", dir.path().join("db").display()),
            None,
        )?;
        db.migrate()?;
        let owner = "owner@example.com";
        let viewer = "viewer@example.com";
        db.record_project(owner, "one", "Project")?;
        db.record_project(owner, "two", "Other")?;
        db.record_project(viewer, "one", "My checkout")?;
        assert_eq!(db.projects(viewer)?.len(), 1);
        db.set_project_public(owner, "one", true)?;
        let visible = db.projects(viewer)?;
        assert_eq!(visible.len(), 2);
        assert!(visible.contains(&(
            owner.into(),
            "one".into(),
            "Project".into(),
            "public".into(),
            0
        )));
        db.set_project_public(owner, "one", false)?;
        assert_eq!(db.projects(viewer)?.len(), 1);
        assert_eq!(db.projects(owner)?.len(), 2);
        Ok(())
    }

    #[test]
    fn removing_a_skill_or_project_deletes_only_its_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        removal_contract(&format!("sqlite://{}", dir.path().join("db").display()))
    }

    #[test]
    #[ignore = "requires a disposable empty Postgres database in AGENTSYNC_TEST_DATABASE_URL"]
    fn postgres_removal_contract() -> Result<()> {
        removal_contract(&std::env::var("AGENTSYNC_TEST_DATABASE_URL")?)
    }

    #[test]
    #[ignore = "requires a disposable empty MySQL/MariaDB database in AGENTSYNC_TEST_MYSQL_URL"]
    fn mysql_removal_contract() -> Result<()> {
        removal_contract(&std::env::var("AGENTSYNC_TEST_MYSQL_URL")?)
    }

    fn removal_contract(url: &str) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Database::connect(url, None)?;
        db.migrate()?;
        let author = db.author_identity()?;
        db.register_user(&author)?;
        let context = |scope, key: &str| SyncContext {
            scope,
            project_key: key.into(),
            project_root: dir.path().into(),
        };
        let file = |kind, path: &str| LocalResource {
            kind,
            path: path.into(),
            source: dir.path().join("unused"),
            content: path.as_bytes().to_vec(),
            modified_at: SystemTime::now(),
        };
        let global = context(Scope::Global, "");
        let project = context(Scope::Project, "one");
        let other = context(Scope::Project, "two");
        let skills = [
            "skills/a/SKILL.md",
            "skills/a/notes.md",
            "skills/ab/SKILL.md",
        ]
        .map(|path| file(ResourceKind::Skills, path));
        db.push(&author, &global, Visibility::Private, &skills)?;
        let one = "claude/projects/-work-one/s1.jsonl";
        let companion = "claude/projects/-work-one/s1/subagents/agent.jsonl";
        let two = "claude/projects/-work-two/s2.jsonl";
        let histories = |paths: &[&str]| {
            paths
                .iter()
                .map(|path| file(ResourceKind::Histories, path))
                .collect::<Vec<_>>()
        };
        db.push(
            &author,
            &project,
            Visibility::Private,
            &histories(&[one, companion]),
        )?;
        db.push(&author, &other, Visibility::Private, &histories(&[two]))?;
        db.push(
            &author,
            &global,
            Visibility::Private,
            &histories(&[
                "claude/history.jsonl",
                "claude/projects/-elsewhere/s1.jsonl",
                two,
            ]),
        )?;
        db.record_project(&author, "one", "One")?;
        db.set_project_public(&author, "one", true)?;
        db.record_project(&author, "two", "Two")?;

        let removed_at = SystemTime::now();
        assert_eq!(
            db.remove_skill(&author, Scope::Global, "", "a", removed_at)?,
            2
        );
        let left: Vec<_> = db
            .skills(&author)?
            .into_iter()
            .map(|s| s.resource.path)
            .collect();
        assert_eq!(left, ["skills/ab/SKILL.md"]);

        assert_eq!(db.remove_project_sessions(&author, "one", removed_at)?, 1);
        let mut left: Vec<_> = db
            .resource_paths_for_test(&author)?
            .into_iter()
            .map(|(scope, _, path)| format!("{scope}:{path}"))
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "global:claude/history.jsonl",
                format!("global:{two}").as_str(),
                format!("project:{two}").as_str()
            ]
        );
        let projects: Vec<_> = db.projects(&author)?.into_iter().map(|row| row.1).collect();
        assert_eq!(projects, ["two"]);

        let files = db.session_files(&author)?;
        assert_eq!(files.len(), 3);
        for file in &files {
            let age = removed_at
                .duration_since(file.active_at)
                .unwrap_or_default();
            assert!(age < std::time::Duration::from_secs(60), "{file:?}");
        }
        assert_eq!(
            db.remove_sessions(&author, &BTreeSet::from(["s2".to_owned()]), removed_at)?,
            2
        );
        let left = db.session_files(&author)?;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].path, "claude/history.jsonl");

        // Removal covers one scope.
        let agents = |paths: &[&str]| {
            paths
                .iter()
                .map(|path| file(ResourceKind::Instructions, path))
                .collect::<Vec<_>>()
        };
        db.push(
            &author,
            &global,
            Visibility::Private,
            &agents(&["AGENTS.md"]),
        )?;
        db.push(
            &author,
            &project,
            Visibility::Private,
            &agents(&["AGENTS.md", "docs/AGENTS.md"]),
        )?;
        assert_eq!(db.documents(&author, ResourceKind::Instructions)?.len(), 3);
        assert_eq!(db.skills(&author)?.len(), 1, "kinds stay apart");
        assert_eq!(
            db.remove_documents(
                &author,
                ResourceKind::Instructions,
                Scope::Project,
                "one",
                removed_at
            )?,
            2
        );
        let left: Vec<_> = db
            .documents(&author, ResourceKind::Instructions)?
            .into_iter()
            .map(|row| (row.scope, row.resource.path))
            .collect();
        assert_eq!(left, [(Scope::Global, "AGENTS.md".to_owned())]);

        let mut removals: Vec<_> = db
            .removals(&author)?
            .into_iter()
            .map(|removal| (removal.kind, removal.project_key, removal.name))
            .collect();
        removals.sort_by(|a, b| a.2.cmp(&b.2));
        assert_eq!(
            removals,
            [
                (
                    ResourceKind::Instructions,
                    "one".to_owned(),
                    "AGENTS.md".to_owned()
                ),
                (ResourceKind::Skills, String::new(), "a".to_owned()),
                (
                    ResourceKind::Instructions,
                    "one".to_owned(),
                    "docs/AGENTS.md".to_owned()
                ),
                (ResourceKind::Histories, String::new(), "s1".to_owned()),
                (ResourceKind::Histories, String::new(), "s2".to_owned()),
            ]
        );
        Ok(())
    }

    #[test]
    fn sqlite_legacy_label_contract() -> Result<()> {
        let dir = tempfile::tempdir()?;
        legacy_label_contract(&format!("sqlite://{}", dir.path().join("db").display()))
    }

    #[test]
    #[ignore = "requires a disposable Postgres database in AGENTSYNC_TEST_DATABASE_URL"]
    fn postgres_legacy_label_contract() -> Result<()> {
        legacy_label_contract(&std::env::var("AGENTSYNC_TEST_DATABASE_URL")?)
    }

    #[test]
    #[ignore = "requires a disposable MySQL/MariaDB database in AGENTSYNC_TEST_MYSQL_URL"]
    fn mysql_legacy_label_contract() -> Result<()> {
        legacy_label_contract(&std::env::var("AGENTSYNC_TEST_MYSQL_URL")?)
    }

    #[test]
    #[ignore = "requires a disposable libSQL server in AGENTSYNC_TEST_LIBSQL_URL"]
    fn libsql_legacy_label_contract() -> Result<()> {
        legacy_label_contract(&std::env::var("AGENTSYNC_TEST_LIBSQL_URL")?)
    }

    /// Turn an empty archive into one an earlier version created.
    fn downgrade(db: &mut Database) -> Result<()> {
        let current = match &mut db.backend {
            Backend::Postgres(_) => {
                for sql in [
                    "ALTER TABLE agentsync_resources DROP CONSTRAINT agentsync_resources_private_kinds_check",
                    "ALTER TABLE agentsync_resources DROP CONSTRAINT agentsync_resources_kind_check",
                    "ALTER TABLE agentsync_resources ADD CONSTRAINT agentsync_resources_kind_check CHECK (kind IN ('tools', 'skills', 'histories', 'instructions'))",
                ] {
                    db.execute(sql, &[])?;
                }
                return Ok(());
            }
            Backend::Portable(portable) if portable.is_mysql() => {
                include_str!("../migrations/mysql/0001_initial.sql")
            }
            _ => SQLITE_SCHEMA,
        };
        let earlier = current
            .replace(",'memory','config'))", "))")
            .replace("NOT IN ('histories','memory','config')", "<> 'histories'")
            .replace("CONSTRAINT agentsync_resources_kind_check ", "")
            .replace("CONSTRAINT agentsync_resources_private_kinds_check ", "");
        db.execute("DROP TABLE agentsync_resources", &[])?;
        for sql in earlier.split(';').filter(|sql| !sql.trim().is_empty()) {
            db.execute(sql, &[])?;
        }
        db.execute("UPDATE agentsync_schema SET version=1", &[])?;
        Ok(())
    }

    fn document(kind: ResourceKind, path: &str, text: &str) -> LocalResource {
        LocalResource {
            kind,
            path: path.into(),
            source: "/unused".into(),
            content: text.into(),
            modified_at: SystemTime::now(),
        }
    }

    /// Older copies are deduplicated, limited and readable; exclusions persist.
    fn versions_contract(db: &mut Database, author: &str, context: &SyncContext) -> Result<()> {
        let memory = document(ResourceKind::Memory, "memory/a.md", "note");
        db.push(author, context, Visibility::Public, &[memory])?;
        let rows = db.pull(
            author,
            author,
            context,
            Some(ResourceKind::Memory),
            Rows::Index,
        )?;
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].size, rows[0].content.len()), (4, 0));
        assert_eq!(rows[0].visibility, Visibility::Private);

        let file = |path: &str| FileId {
            kind: ResourceKind::Memory,
            scope: Scope::Project,
            project_key: context.project_key.clone(),
            path: path.into(),
        };
        let a = file("memory/a.md");
        for number in 0..12 {
            db.save_version(author, &a, format!("copy {number}").as_bytes())?;
        }
        db.save_version(author, &a, b"copy 5")?;
        db.save_version(
            author,
            &file("memory/b.md"),
            "\u{e9}".repeat(5000).as_bytes(),
        )?;
        let saved = db.versions(author, ResourceKind::Memory, Scope::Project, "legacy")?;
        let of_a: Vec<_> = saved.iter().filter(|version| version.file == a).collect();
        let previews: Vec<_> = of_a.iter().map(|v| v.preview.as_str()).collect();
        assert_eq!(previews[..3], ["copy 5", "copy 11", "copy 10"]);
        assert_eq!(previews.len(), 10);
        assert_eq!(of_a[0].size, 6);
        assert_eq!(db.version_content(author, &of_a[1].id)?, b"copy 11");
        let digest = sha256(b"copy 10");
        let found = db.version_with_digest(author, &a, &digest)?;
        assert_eq!(found.as_deref(), Some(b"copy 10".as_slice()));
        assert_eq!(db.version_with_digest(author, &a, "missing")?, None);
        let b = saved.iter().find(|version| version.file != a).unwrap();
        assert_eq!((b.size, b.preview.chars().count()), (10_000, 2000));
        assert!(db.version_content("other@example.com", &b.id).is_err());

        // Removing the files for good removes their older copies, and no others.
        let session = "0b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a21";
        for id in [session, "1b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a22"] {
            let transcript = FileId {
                kind: ResourceKind::Histories,
                scope: Scope::Global,
                project_key: String::new(),
                path: format!("claude/projects/-app/{id}.jsonl"),
            };
            db.save_version(author, &transcript, b"{}")?;
        }
        let now = SystemTime::now();
        db.remove_sessions(author, &BTreeSet::from([session.to_owned()]), now)?;
        let kept = db.versions(author, ResourceKind::Histories, Scope::Global, "")?;
        assert_eq!(kept.len(), 1);
        assert!(!kept[0].file.path.contains(session));
        let kind = ResourceKind::Memory;
        assert_eq!(
            db.remove_documents(author, kind, Scope::Project, "legacy", now)?,
            1
        );
        assert!(
            db.versions(author, kind, Scope::Project, "legacy")?
                .is_empty()
        );

        db.set_project_excluded(author, "legacy", "Legacy", true)?;
        db.set_project_excluded(author, "legacy", "Legacy", true)?;
        assert_eq!(
            db.excluded_projects(author)?,
            BTreeMap::from([("legacy".to_owned(), "Legacy".to_owned())])
        );
        db.set_project_excluded(author, "legacy", "Legacy", false)?;
        assert!(db.excluded_projects(author)?.is_empty());

        let kind = ResourceKind::Memory;
        db.record_removal(author, kind, "legacy", "deleted:x", SystemTime::now())?;
        assert!(
            db.removals(author)?
                .iter()
                .any(|removal| removal.name == "deleted:x")
        );
        db.forget_removal(author, kind, "legacy", "deleted:x")?;
        assert!(
            !db.removals(author)?
                .iter()
                .any(|removal| removal.name == "deleted:x")
        );
        Ok(())
    }

    /// An archive of an earlier version accepts the newer kinds of files. Rows
    /// stored under the old label move to the new one; what only Codex used
    /// stays until it is removed on request.
    fn legacy_label_contract(url: &str) -> Result<()> {
        let mut db = Database::connect(url, None)?;
        db.migrate()?;
        downgrade(&mut db)?;
        let author = db.author_identity()?;
        db.register_user(&author)?;
        let context = |scope, key: &str| SyncContext {
            scope,
            project_key: key.into(),
            project_root: "/unused".into(),
        };
        let global = context(Scope::Global, "");
        let project = context(Scope::Project, "legacy");
        let push = |db: &mut Database, context: &SyncContext, kind, path: &str, text: &str, age| {
            let file = LocalResource {
                kind,
                path: path.into(),
                source: "/unused".into(),
                content: text.into(),
                modified_at: SystemTime::now() - std::time::Duration::from_secs(age),
            };
            db.push(&author, context, Visibility::Private, &[file])
        };
        let (skills, instructions) = (ResourceKind::Skills, ResourceKind::Instructions);
        let legacy = [
            (&global, skills, "skills/legacy-a/SKILL.md"),
            (&global, skills, "skills/legacy-b/SKILL.md"),
            (&project, skills, ".claude/skills/legacy-c/SKILL.md"),
            (&project, instructions, "legacy/AGENTS.md"),
            (&global, instructions, "legacy-global/AGENTS.md"),
            (&global, ResourceKind::Histories, "codex/sessions/one.jsonl"),
        ];
        for (index, (context, kind, path)) in legacy.into_iter().enumerate() {
            push(&mut db, context, kind, path, "old label", 50)?;
            if matches!(db.backend, Backend::Postgres(_)) {
                db.execute(
                    "UPDATE agentsync_resources SET agent=? WHERE path=?",
                    &[LEGACY_AGENT.into(), path.into()],
                )?;
                db.execute(
                    "UPDATE agentsync_skill_versions SET agent=? WHERE skill_name LIKE ?",
                    &[LEGACY_AGENT.into(), "legacy-%".into()],
                )?;
            } else {
                db.execute(
                    "UPDATE agentsync_resources SET agent=?,resource_key=? WHERE path=?",
                    &[
                        LEGACY_AGENT.into(),
                        format!("legacy-{index}").as_str().into(),
                        path.into(),
                    ],
                )?;
            }
        }
        // Another device already uploaded two of them under the new label.
        push(
            &mut db,
            &global,
            skills,
            "skills/legacy-a/SKILL.md",
            "newer",
            10,
        )?;
        push(
            &mut db,
            &global,
            skills,
            "skills/legacy-b/SKILL.md",
            "older",
            90,
        )?;

        db.migrate()?;
        db.migrate()?;
        let mut stored: Vec<_> = db
            .skills(&author)?
            .into_iter()
            .chain(db.documents(&author, ResourceKind::Instructions)?)
            .filter(|row| row.resource.path.contains("legacy"))
            .map(|row| {
                let content = String::from_utf8(row.resource.content).unwrap();
                (row.resource.path, content)
            })
            .collect();
        stored.sort();
        let expected = [
            (".claude/skills/legacy-c/SKILL.md", "old label"),
            ("legacy/AGENTS.md", "old label"),
            ("skills/legacy-a/SKILL.md", "newer"),
            ("skills/legacy-b/SKILL.md", "old label"),
        ];
        assert_eq!(
            stored,
            expected.map(|(path, text)| (path.to_owned(), text.to_owned()))
        );
        // A renamed row is still found by its key, so an edit updates it in place.
        push(
            &mut db,
            &project,
            instructions,
            "legacy/AGENTS.md",
            "edited",
            0,
        )?;
        let edited = db.pull(
            &author,
            &author,
            &project,
            Some(instructions),
            Rows::File("legacy/AGENTS.md"),
        )?;
        assert_eq!(edited.len(), 1);
        assert_eq!(edited[0].content, b"edited");

        versions_contract(&mut db, &author, &project)?;

        let data = db.codex_data(&author)?;
        assert_eq!(
            data.files,
            BTreeMap::from([("histories".to_owned(), 1), ("instructions".to_owned(), 1)])
        );
        assert_eq!(data.bytes, 2 * "old label".len() as u64);
        assert_eq!(db.remove_codex_data(&author)?, 2);
        assert_eq!(db.codex_data(&author)?, CodexData::default());
        assert!(db.skills(&author)?.len() >= 3);
        Ok(())
    }

    #[test]
    fn cancelling_after_a_batch_restores_sql_and_local_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = Database::connect(
            &format!("sqlite://{}", directory.path().join("archive.db").display()),
            None,
        )
        .unwrap();
        database.migrate().unwrap();
        let author = database.author_identity().unwrap();
        database.register_user(&author).unwrap();
        let context = SyncContext {
            scope: Scope::Global,
            project_key: String::new(),
            project_root: directory.path().into(),
        };
        let original = directory.path().join("old");
        let created = directory.path().join("new");
        fs::write(&original, "original").unwrap();
        let modified = fs::metadata(&original).unwrap().modified().unwrap();
        let token = Cancellation::default();
        let result = token.run(|| {
            database.transaction(|db| {
                let resource = LocalResource {
                    kind: ResourceKind::Skills,
                    path: "skills/demo/SKILL.md".into(),
                    source: original.clone(),
                    content: b"change".to_vec(),
                    modified_at: SystemTime::now(),
                };
                db.push(&author, &context, Visibility::Private, &[resource])?;
                before_write(&original)?;
                fs::write(&original, "changed")?;
                before_write(&created)?;
                fs::write(&created, "new")?;
                assert!(token.cancel());
                Ok(())
            })
        });
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(fs::read(original.as_path()).unwrap(), b"original");
        assert_eq!(
            fs::metadata(original).unwrap().modified().unwrap(),
            modified
        );
        assert!(!created.exists());
        assert!(database.skills(&author).unwrap().is_empty());
    }
}
