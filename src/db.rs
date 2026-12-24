//! SQL backend routing shared by the TUI and noninteractive commands.
mod libsql;
mod portable;
mod postgres;
mod url;

use crate::model::{
    Archive, LocalResource, RemoteResource, ResourceKind, ResourceSelection, ResourceSummary, Rows,
    Scope, StoredResource, SyncContext, Visibility, session_id, skill_name,
};
use anyhow::{Context, Result};
use std::{
    collections::BTreeSet,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
pub use url::{normalize_database_url, validate_database_url};

pub struct ListFilter<'a> {
    pub viewer_email: &'a str,
    pub archive: Archive,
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

/// The pull statement shared by the backends with `?` placeholders.
fn pull_query(rows: Rows<'_>) -> String {
    let content = match rows {
        Rows::Index => "NULL",
        Rows::Full | Rows::File(_) => "content",
    };
    format!(
        "SELECT kind,path,{content},content_sha256,visibility,author_email,source_modified_at,sync_version FROM agentsync_resources WHERE agent=? AND scope=? AND project_key=? AND (? IS NULL OR kind=?) AND author_email=? AND (visibility='public' OR author_email=?) AND (? IS NULL OR path=?) ORDER BY kind,path"
    )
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
        dispatch!(self, migrate)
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
        agent: Archive,
        context: &SyncContext,
        visibility: Visibility,
        resources: &[LocalResource],
    ) -> Result<usize> {
        let uploads = resources
            .iter()
            .map(|resource| (resource, visibility))
            .collect::<Vec<_>>();
        self.push_with_visibility(author, agent, context, &uploads)
    }
    pub fn push_with_visibility(
        &mut self,
        author: &str,
        agent: Archive,
        context: &SyncContext,
        resources: &[(&LocalResource, Visibility)],
    ) -> Result<usize> {
        if self.bulk {
            return dispatch!(self, write_batch, author, agent, context, resources);
        }
        dispatch!(
            self,
            push_with_visibility,
            author,
            agent,
            context,
            resources
        )
    }
    pub fn pull(
        &mut self,
        viewer: &str,
        author: &str,
        agent: Archive,
        context: &SyncContext,
        kind: Option<ResourceKind>,
        rows: Rows<'_>,
    ) -> Result<Vec<RemoteResource>> {
        dispatch!(self, pull, viewer, author, agent, context, kind, rows)
    }
    /// Download the content of a file listed by an index pull.
    pub fn fetch(
        &mut self,
        author: &str,
        agent: Archive,
        context: &SyncContext,
        listed: &RemoteResource,
    ) -> Result<RemoteResource> {
        self.pull(
            author,
            author,
            agent,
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
        agent: Archive,
        kind: ResourceKind,
        rows: &[ResourceLocation],
    ) -> Result<usize> {
        dispatch!(self, delete_resources, author, agent, kind, rows)
    }
    /// Every skill file visible to `viewer`.
    pub fn skills(&mut self, viewer: &str) -> Result<Vec<StoredResource>> {
        dispatch!(
            self,
            resources,
            viewer,
            Archive::Skills,
            ResourceKind::Skills
        )
    }
    /// Every `AGENTS.md` file visible to `viewer`.
    pub fn instructions(&mut self, viewer: &str) -> Result<Vec<StoredResource>> {
        let kind = ResourceKind::Instructions;
        dispatch!(
            self,
            resources,
            viewer,
            ResourceSelection::Instructions.archive(),
            kind
        )
    }
    /// Delete the `AGENTS.md` files of one of `author`'s scopes and record each
    /// removal. Returns the number of files deleted.
    pub fn remove_instructions(
        &mut self,
        author: &str,
        scope: Scope,
        project_key: &str,
        removed_at: SystemTime,
    ) -> Result<usize> {
        let archive = ResourceSelection::Instructions.archive();
        let kind = ResourceKind::Instructions;
        let rows: Vec<_> = dispatch!(self, resource_paths, author, archive, kind)?
            .into_iter()
            .filter(|(row_scope, key, _)| *row_scope == scope && key == project_key)
            .collect();
        let deleted = dispatch!(self, delete_resources, author, archive, kind, &rows)?;
        let names: Vec<_> = rows.into_iter().map(|(_, key, path)| (key, path)).collect();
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
        let archive = Archive::Skills;
        let rows: Vec<_> = dispatch!(self, resource_paths, author, archive, ResourceKind::Skills)?
            .into_iter()
            .filter(|(row_scope, key, path)| {
                *row_scope == scope && key == project_key && skill_name(path) == Some(name)
            })
            .collect();
        let deleted = dispatch!(
            self,
            delete_resources,
            author,
            archive,
            ResourceKind::Skills,
            &rows
        )?;
        dispatch!(
            self,
            delete_skill_versions,
            author,
            archive,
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
    /// their copies in the global archive, and record each session's removal.
    /// Returns the number of sessions removed.
    pub fn remove_project_sessions(
        &mut self,
        author: &str,
        project_key: &str,
        removed_at: SystemTime,
    ) -> Result<usize> {
        let archive = Archive::Histories;
        let stored = dispatch!(
            self,
            resource_paths,
            author,
            archive,
            ResourceKind::Histories
        )?;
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
            archive,
            ResourceKind::Histories,
            &rows
        )?;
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
        let archive = Archive::Histories;
        let kind = ResourceKind::Histories;
        let rows: Vec<_> = dispatch!(self, resource_paths, author, archive, kind)?
            .into_iter()
            .filter(|(_, _, path)| session_id(path).is_some_and(|id| sessions.contains(id)))
            .collect();
        let deleted = dispatch!(self, delete_resources, author, archive, kind, &rows)?;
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
    #[cfg(test)]
    fn resource_paths_for_test(&mut self, author: &str) -> Result<Vec<ResourceLocation>> {
        dispatch!(
            self,
            resource_paths,
            author,
            Archive::Histories,
            ResourceKind::Histories
        )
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
        db.push(
            &author,
            Archive::Skills,
            &global,
            Visibility::Private,
            &skills,
        )?;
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
            Archive::Histories,
            &project,
            Visibility::Private,
            &histories(&[one, companion]),
        )?;
        db.push(
            &author,
            Archive::Histories,
            &other,
            Visibility::Private,
            &histories(&[two]),
        )?;
        db.push(
            &author,
            Archive::Histories,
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

        // AGENTS.md files share the skills archive; removal covers one scope.
        let instructions = Archive::Skills;
        let agents = |paths: &[&str]| {
            paths
                .iter()
                .map(|path| file(ResourceKind::Instructions, path))
                .collect::<Vec<_>>()
        };
        db.push(
            &author,
            instructions,
            &global,
            Visibility::Private,
            &agents(&["AGENTS.md"]),
        )?;
        db.push(
            &author,
            instructions,
            &project,
            Visibility::Private,
            &agents(&["AGENTS.md", "docs/AGENTS.md"]),
        )?;
        assert_eq!(db.instructions(&author)?.len(), 3);
        assert_eq!(db.skills(&author)?.len(), 1, "kinds stay apart");
        assert_eq!(
            db.remove_instructions(&author, Scope::Project, "one", removed_at)?,
            2
        );
        let left: Vec<_> = db
            .instructions(&author)?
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
                db.push(
                    &author,
                    Archive::Skills,
                    &context,
                    Visibility::Private,
                    &[resource],
                )?;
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
