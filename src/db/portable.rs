//! SQLite and MySQL/MariaDB storage with a common, parameterized query contract.
//! Timestamps use signed UTC microseconds to avoid driver-specific conversions.
use super::{
    AGENT, ListFilter,
    url::{portable_url, sqlite_options},
    value::Value,
};
use crate::model::{
    LocalResource, RemoteResource, ResourceKind, ResourceSummary, Rows, Scope, StoredResource,
    SyncContext, Visibility, parse_kind, parse_visibility, validate_relative_path,
};
use anyhow::{Context, Result, bail};
use sqlx::{
    AnyConnection, Connection, Row, ValueRef,
    any::{AnyArguments, AnyRow, AnyTypeInfoKind},
    query::Query,
};
use std::{
    fs::OpenOptions,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::runtime::{Builder, Runtime};

pub(super) struct PortableDatabase {
    connection: AnyConnection,
    runtime: Runtime,
    mysql: bool,
    role: String,
}
impl PortableDatabase {
    pub fn connect(url: &str, ca: Option<&Path>) -> Result<Self> {
        sqlx::any::install_default_drivers();
        let mysql = !url.starts_with("sqlite:");
        let url = portable_url(url, ca)?;
        if !mysql {
            let options = sqlite_options(&url)?;
            let path = options.get_filename();
            // Creating the file ourselves gives credentials/history private initial permissions.
            // Explicit mode=rw retains SQLite's open-existing-only behavior.
            if !path.exists() && !url.contains("mode=rw&") && !url.ends_with("mode=rw") {
                let mut file = OpenOptions::new();
                file.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    file.mode(0o600);
                }
                match file.open(path) {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(e).context(
                            "could not create the SQLite database; its parent directory must exist",
                        );
                    }
                }
            }
        }
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let mut connection = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10),AnyConnection::connect(&url)).await
        }).context("database connection timed out")?.context("could not connect to the SQL database; check the URL, credentials, path and TLS configuration")?;
        if !mysql {
            runtime.block_on(sqlx::query("PRAGMA foreign_keys = ON").execute(&mut connection))?;
            runtime
                .block_on(sqlx::query("PRAGMA busy_timeout = 10000").execute(&mut connection))?;
        }
        let role = if mysql {
            runtime.block_on(
                sqlx::query_scalar::<_, String>("SELECT CURRENT_USER()").fetch_one(&mut connection),
            )?
        } else {
            "sqlite".into()
        };
        Ok(Self {
            connection,
            runtime,
            mysql,
            role,
        })
    }
    pub fn migrate(&mut self) -> Result<()> {
        self.runtime.block_on(async {
            sqlx::query("CREATE TABLE IF NOT EXISTS agentsync_schema (version BIGINT PRIMARY KEY)")
                .execute(&mut self.connection)
                .await?;
            let versions = sqlx::query_scalar::<_, i64>("SELECT version FROM agentsync_schema")
                .fetch_all(&mut self.connection)
                .await?;
            if versions
                .iter()
                .any(|version| !(1..=super::SCHEMA_VERSION).contains(version))
            {
                bail!("unsupported AgentSync SQL schema version; database was not migrated");
            }
            let migration = if self.mysql {
                include_str!("../../migrations/mysql/0001_initial.sql")
            } else {
                super::SQLITE_SCHEMA
            };
            // Both schemas are idempotent. MySQL DDL commits implicitly.
            for statement in migration.split(';').filter(|sql| !sql.trim().is_empty()) {
                sqlx::query(statement)
                    .execute(&mut self.connection)
                    .await
                    .context("could not initialize AgentSync SQL schema")?;
            }
            if versions.is_empty() {
                sqlx::query("INSERT INTO agentsync_schema(version) VALUES (?)")
                    .bind(super::SCHEMA_VERSION)
                    .execute(&mut self.connection)
                    .await?;
            }
            Ok(())
        })
    }
    /// Widen the constraints of a version 1 table in place. MySQL commits each
    /// statement, so a second attempt must find whatever the first one left.
    pub fn widen_mysql_checks(&mut self) -> Result<()> {
        let names = self.query("SELECT t.CONSTRAINT_NAME FROM information_schema.TABLE_CONSTRAINTS t JOIN information_schema.CHECK_CONSTRAINTS c ON c.CONSTRAINT_SCHEMA=t.CONSTRAINT_SCHEMA AND c.CONSTRAINT_NAME=t.CONSTRAINT_NAME WHERE t.TABLE_SCHEMA=DATABASE() AND t.TABLE_NAME='agentsync_resources' AND t.CONSTRAINT_TYPE='CHECK' AND (c.CHECK_CLAUSE LIKE '%instructions%' OR c.CHECK_CLAUSE LIKE '%memory%') GROUP BY t.CONSTRAINT_NAME", &[])?;
        for mut row in names {
            let name = row.remove(0).text()?.replace('`', "``");
            // MySQL before 8.0.19 knows only DROP CHECK; MariaDB only DROP CONSTRAINT.
            self.command(&format!(
                "ALTER TABLE agentsync_resources DROP CONSTRAINT `{name}`"
            ))
            .or_else(|_| {
                self.command(&format!(
                    "ALTER TABLE agentsync_resources DROP CHECK `{name}`"
                ))
            })?;
        }
        self.command("ALTER TABLE agentsync_resources ADD CONSTRAINT agentsync_resources_kind_check CHECK (kind IN ('tools','skills','histories','instructions','memory','config')), ADD CONSTRAINT agentsync_resources_private_kinds_check CHECK (kind NOT IN ('histories','memory','config') OR visibility = 'private')")
    }
    pub fn is_mysql(&self) -> bool {
        self.mysql
    }
    pub fn author_identity(&mut self) -> Result<String> {
        let users = self.runtime.block_on(
            sqlx::query_scalar::<_, String>(
                "SELECT email FROM agentsync_users WHERE database_role = ? ORDER BY email",
            )
            .bind(&self.role)
            .fetch_all(&mut self.connection),
        )?;
        match users.as_slice() {
            [author] => Ok(author.clone()),
            [] if !self.mysql => Ok("sqlite@local".into()),
            [] => Ok(format!("{}@mysql", hex::encode(self.role.as_bytes()))),
            _ => bail!(
                "multiple authors use this database login; keep your existing config.toml to select the original identity"
            ),
        }
    }
    pub fn register_user(&mut self, email: &str) -> Result<()> {
        self.runtime.block_on(async {
            let now = timestamp(SystemTime::now())?;
            let insert = if self.mysql { "INSERT INTO agentsync_users(email,database_role,created_at,last_seen_at) VALUES (?,?,?,?) ON DUPLICATE KEY UPDATE email=agentsync_users.email" }
                else { "INSERT INTO agentsync_users(email,database_role,created_at,last_seen_at) VALUES (?,?,?,?) ON CONFLICT(email) DO NOTHING" };
            sqlx::query(insert).bind(email).bind(&self.role).bind(now).bind(now).execute(&mut self.connection).await?;
            let role: String = sqlx::query_scalar("SELECT database_role FROM agentsync_users WHERE email=?").bind(email).fetch_one(&mut self.connection).await?;
            if role != self.role { bail!("author {email} is already registered with a different SQL login"); }
            sqlx::query("UPDATE agentsync_users SET last_seen_at=? WHERE email=? AND database_role=?").bind(now).bind(email).bind(&self.role).execute(&mut self.connection).await?;
            Ok(())
        })
    }
    pub fn push_with_visibility(
        &mut self,
        author: &str,
        context: &SyncContext,
        resources: &[(&LocalResource, Visibility)],
    ) -> Result<usize> {
        self.command("BEGIN")?;
        let result = self.write_batch(author, context, resources);
        if result.is_ok() {
            self.command("COMMIT")?;
        } else {
            self.command("ROLLBACK")?;
        }
        result
    }
    pub fn begin_sync(&mut self) -> Result<()> {
        if self.mysql {
            self.command("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")?;
            self.command("BEGIN")
        } else {
            self.command("BEGIN IMMEDIATE")
        }
    }
    pub fn record_project(&mut self, author: &str, key: &str, name: &str) -> Result<()> {
        let sql = if self.mysql {
            "INSERT INTO agentsync_session_projects(author_email,project_key,name) VALUES (?,?,?) ON DUPLICATE KEY UPDATE project_key=VALUES(project_key)"
        } else {
            "INSERT INTO agentsync_session_projects(author_email,project_key,name) VALUES (?,?,?) ON CONFLICT(author_email,project_key) DO NOTHING"
        };
        self.runtime.block_on(
            sqlx::query(sql)
                .bind(author)
                .bind(key)
                .bind(name)
                .execute(&mut self.connection),
        )?;
        Ok(())
    }
    pub fn projects(&mut self, viewer: &str) -> Result<Vec<super::ProjectRow>> {
        self.runtime.block_on(async {
            sqlx::query(super::HISTORY_PROJECTS)
                .bind(viewer)
                .fetch_all(&mut self.connection)
                .await?
                .iter()
                .map(|r| {
                    Ok((
                        text(r, 0)?,
                        text(r, 1)?,
                        text(r, 2)?,
                        text(r, 3)?,
                        r.try_get(4)?,
                    ))
                })
                .collect()
        })
    }
    pub fn set_project_public(&mut self, author: &str, key: &str, public: bool) -> Result<()> {
        let sql = if public && self.mysql {
            "INSERT INTO agentsync_public_projects(author_email,project_key) VALUES (?,?) ON DUPLICATE KEY UPDATE project_key=VALUES(project_key)"
        } else if public {
            "INSERT INTO agentsync_public_projects(author_email,project_key) VALUES (?,?) ON CONFLICT(author_email,project_key) DO NOTHING"
        } else {
            "DELETE FROM agentsync_public_projects WHERE author_email=? AND project_key=?"
        };
        self.runtime.block_on(
            sqlx::query(sql)
                .bind(author)
                .bind(key)
                .execute(&mut self.connection),
        )?;
        Ok(())
    }
    pub fn resource_paths(
        &mut self,
        author: &str,
        kind: ResourceKind,
    ) -> Result<Vec<super::ResourceLocation>> {
        self.runtime.block_on(async {
            sqlx::query("SELECT scope,project_key,path FROM agentsync_resources WHERE author_email=? AND agent=? AND kind=?")
                .bind(author)
                .bind(AGENT)
                .bind(kind.as_str())
                .fetch_all(&mut self.connection)
                .await?
                .iter()
                .map(|row| Ok((scope(&text(row, 0)?)?, text(row, 1)?, text(row, 2)?)))
                .collect()
        })
    }
    pub fn session_files(&mut self, author: &str) -> Result<Vec<super::SessionFileRow>> {
        self.runtime.block_on(async {
            sqlx::query("SELECT scope,project_key,path,COALESCE(source_modified_at,updated_at) FROM agentsync_resources WHERE author_email=? AND agent=? AND kind=?")
                .bind(author)
                .bind(AGENT)
                .bind(ResourceKind::Histories.as_str())
                .fetch_all(&mut self.connection)
                .await?
                .iter()
                .map(|row| {
                    Ok((
                        scope(&text(row, 0)?)?,
                        text(row, 1)?,
                        text(row, 2)?,
                        row.try_get(3)?,
                    ))
                })
                .collect()
        })
    }
    pub fn delete_resources(
        &mut self,
        author: &str,
        kind: ResourceKind,
        rows: &[super::ResourceLocation],
    ) -> Result<usize> {
        self.runtime.block_on(async {
            let mut deleted = 0;
            for (row_scope, key, path) in rows {
                crate::operation::check()?;
                deleted += sqlx::query("DELETE FROM agentsync_resources WHERE author_email=? AND agent=? AND kind=? AND scope=? AND project_key=? AND path=?")
                    .bind(author)
                    .bind(AGENT)
                    .bind(kind.as_str())
                    .bind(row_scope.as_str())
                    .bind(key)
                    .bind(path)
                    .execute(&mut self.connection)
                    .await?
                    .rows_affected();
            }
            Ok(usize::try_from(deleted)?)
        })
    }
    pub fn delete_skill_versions(
        &mut self,
        _author: &str,
        _scope: Scope,
        _key: &str,
        _name: &str,
    ) -> Result<()> {
        // Skill snapshots are kept only by the Postgres schema.
        Ok(())
    }
    pub fn forget_project(&mut self, author: &str, key: &str) -> Result<()> {
        self.runtime.block_on(async {
            for table in ["agentsync_session_projects", "agentsync_public_projects"] {
                sqlx::query(&format!(
                    "DELETE FROM {table} WHERE author_email=? AND project_key=?"
                ))
                .bind(author)
                .bind(key)
                .execute(&mut self.connection)
                .await?;
            }
            Ok(())
        })
    }
    pub fn record_removals(
        &mut self,
        author: &str,
        kind: ResourceKind,
        names: &[(String, String)],
        removed_at: i64,
    ) -> Result<()> {
        let sql = if self.mysql {
            "INSERT INTO agentsync_removed_resources(author_email,kind,project_key,name,removed_at) VALUES (?,?,?,?,?) ON DUPLICATE KEY UPDATE removed_at=VALUES(removed_at)"
        } else {
            "INSERT INTO agentsync_removed_resources(author_email,kind,project_key,name,removed_at) VALUES (?,?,?,?,?) ON CONFLICT(author_email,kind,project_key,name) DO UPDATE SET removed_at=excluded.removed_at"
        };
        self.runtime.block_on(async {
            for (key, name) in names {
                sqlx::query(sql)
                    .bind(author)
                    .bind(kind.as_str())
                    .bind(key)
                    .bind(name)
                    .bind(removed_at)
                    .execute(&mut self.connection)
                    .await?;
            }
            Ok(())
        })
    }
    pub fn removals(&mut self, author: &str) -> Result<Vec<super::RemovalRow>> {
        self.runtime.block_on(async {
            sqlx::query("SELECT kind,project_key,name,removed_at FROM agentsync_removed_resources WHERE author_email=?")
                .bind(author)
                .fetch_all(&mut self.connection)
                .await?
                .iter()
                .map(|row| Ok((text(row, 0)?, text(row, 1)?, text(row, 2)?, row.try_get(3)?)))
                .collect()
        })
    }
    pub fn execute(&mut self, sql: &str, values: &[Value]) -> Result<u64> {
        let result = self
            .runtime
            .block_on(bound(sql, values).execute(&mut self.connection))?;
        Ok(result.rows_affected())
    }
    pub fn query(&mut self, sql: &str, values: &[Value]) -> Result<Vec<Vec<Value>>> {
        self.runtime
            .block_on(bound(sql, values).fetch_all(&mut self.connection))?
            .iter()
            .map(|row| (0..row.len()).map(|index| value(row, index)).collect())
            .collect()
    }
    pub fn command(&mut self, sql: &str) -> Result<()> {
        // Transaction control must use the text protocol: MySQL cannot prepare it.
        self.runtime
            .block_on(sqlx::raw_sql(sql).execute(&mut self.connection))?;
        Ok(())
    }
    pub fn write_batch(
        &mut self,
        author: &str,
        context: &SyncContext,
        resources: &[(&LocalResource, Visibility)],
    ) -> Result<usize> {
        self.runtime.block_on(async {

            let insert = "INSERT INTO agentsync_resources(resource_key,agent,kind,scope,project_key,path,content,content_sha256,visibility,author_email,source_modified_at,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)";
            let update = if self.mysql { " ON DUPLICATE KEY UPDATE content=VALUES(content),content_sha256=VALUES(content_sha256),visibility=VALUES(visibility),source_modified_at=VALUES(source_modified_at),sync_version=agentsync_resources.sync_version+1,updated_at=VALUES(updated_at)" }
                else { " ON CONFLICT(resource_key) DO UPDATE SET content=excluded.content,content_sha256=excluded.content_sha256,visibility=excluded.visibility,source_modified_at=excluded.source_modified_at,sync_version=agentsync_resources.sync_version+1,updated_at=excluded.updated_at" };
            let query = format!("{insert}{update}");
            for (resource,visibility) in resources {
                crate::operation::check()?; validate_relative_path(&resource.path)?;
                let visibility = resource.kind.visibility(*visibility);
                let key = super::resource_key(author, resource.kind.as_str(), context.scope.as_str(), context.database_project_key(), &resource.path)?;
                let now = timestamp(SystemTime::now())?;
                sqlx::query(&query).bind(key).bind(AGENT).bind(resource.kind.as_str())
                    .bind(context.scope.as_str()).bind(context.database_project_key()).bind(&resource.path)
                    .bind(&resource.content).bind(resource.sha256()).bind(visibility.as_str()).bind(author)
                    .bind(timestamp(resource.modified_at)?).bind(now).bind(now).execute(&mut self.connection).await
                    .with_context(|| format!("could not upload {}",resource.path))?;
            }

            Ok(resources.len())
        })
    }
    pub fn pull(
        &mut self,
        viewer: &str,
        author: &str,
        context: &SyncContext,
        kind: Option<ResourceKind>,
        rows: Rows<'_>,
    ) -> Result<Vec<RemoteResource>> {
        let query = super::pull_query(rows);
        let rows = self.runtime.block_on(
            sqlx::query(&query)
                .bind(AGENT)
                .bind(context.scope.as_str())
                .bind(context.database_project_key())
                .bind(kind.map(ResourceKind::as_str))
                .bind(kind.map(ResourceKind::as_str))
                .bind(author)
                .bind(rows.path())
                .bind(rows.path())
                .bind(viewer)
                .fetch_all(&mut self.connection),
        )?;
        rows.iter()
            .map(|row| {
                Ok(RemoteResource {
                    size: u64::try_from(row.try_get::<i64, _>(8)?)?,
                    ..remote(row)?
                })
            })
            .collect()
    }
    pub fn resources(&mut self, viewer: &str, kind: ResourceKind) -> Result<Vec<StoredResource>> {
        let rows = self.runtime.block_on(sqlx::query("SELECT kind,path,content,content_sha256,visibility,author_email,source_modified_at,sync_version,scope,project_key FROM agentsync_resources WHERE agent=? AND kind=? AND (visibility='public' OR author_email=?) ORDER BY author_email,scope,project_key,path")
            .bind(AGENT).bind(kind.as_str()).bind(viewer).fetch_all(&mut self.connection))?;
        rows.iter()
            .map(|row| {
                Ok(StoredResource {
                    scope: scope(row.try_get(8)?)?,
                    project_key: row.try_get(9)?,
                    resource: remote(row)?,
                })
            })
            .collect()
    }
    pub fn list(&mut self, filter: ListFilter<'_>) -> Result<Vec<ResourceSummary>> {
        let length = if self.mysql {
            "OCTET_LENGTH(content)"
        } else {
            "length(content)"
        };
        let query = format!(
            "SELECT kind,scope,project_key,path,{length} AS size,visibility,author_email,updated_at,sync_version FROM agentsync_resources WHERE agent=? AND (visibility='public' OR author_email=?) AND (? IS NULL OR scope=?) AND (? IS NULL OR kind=?) AND (? IS NULL OR project_key=?) AND (? IS NULL OR visibility=?) AND (? IS NULL OR author_email=?) ORDER BY updated_at DESC,author_email,path"
        );
        let rows = self.runtime.block_on(
            sqlx::query(&query)
                .bind(AGENT)
                .bind(filter.viewer_email)
                .bind(filter.scope.map(Scope::as_str))
                .bind(filter.scope.map(Scope::as_str))
                .bind(filter.kind.map(ResourceKind::as_str))
                .bind(filter.kind.map(ResourceKind::as_str))
                .bind(filter.project_key)
                .bind(filter.project_key)
                .bind(filter.visibility.map(Visibility::as_str))
                .bind(filter.visibility.map(Visibility::as_str))
                .bind(filter.author)
                .bind(filter.author)
                .fetch_all(&mut self.connection),
        )?;
        rows.iter()
            .map(|row| {
                let micros: i64 = row.try_get(7)?;
                let date = chrono::DateTime::from_timestamp_micros(micros)
                    .context("invalid stored update timestamp")?;
                Ok(ResourceSummary {
                    kind: parse_kind(row.try_get(0)?)?,
                    scope: scope(row.try_get(1)?)?,
                    project_key: row.try_get(2)?,
                    path: text(row, 3)?,
                    size: row.try_get(4)?,
                    visibility: parse_visibility(row.try_get(5)?)?,
                    author_email: row.try_get(6)?,
                    updated_at: date.format("%Y-%m-%d %H:%M:%S").to_string(),
                    sync_version: row.try_get(8)?,
                })
            })
            .collect()
    }
    pub fn ping(&mut self) -> Result<String> {
        self.runtime
            .block_on(sqlx::query("SELECT 1").execute(&mut self.connection))?;
        Ok(format!(
            "{} as {}",
            if self.mysql {
                "MySQL/MariaDB"
            } else {
                "SQLite"
            },
            self.role
        ))
    }
}
fn bound<'q>(sql: &'q str, values: &[Value]) -> Query<'q, sqlx::Any, AnyArguments<'q>> {
    values
        .iter()
        .fold(sqlx::query(sql), |query, value| match value {
            Value::Text(text) => query.bind(text.clone()),
            Value::Int(number) => query.bind(*number),
            Value::Blob(bytes) => query.bind(bytes.clone()),
            Value::Null => query.bind(None::<String>),
        })
}
fn value(row: &AnyRow, index: usize) -> Result<Value> {
    let raw = row.try_get_raw(index)?;
    if raw.is_null() {
        return Ok(Value::Null);
    }
    Ok(match raw.type_info().kind() {
        AnyTypeInfoKind::Text => Value::Text(row.try_get(index)?),
        AnyTypeInfoKind::Blob => Value::Blob(row.try_get(index)?),
        _ => Value::Int(row.try_get(index)?),
    })
}
fn timestamp(time: SystemTime) -> Result<i64> {
    let micros = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_micros() as i128,
        Err(e) => -(e.duration().as_micros() as i128),
    };
    i64::try_from(micros).context("timestamp is outside the supported SQL range")
}
fn system_time(micros: i64) -> Result<SystemTime> {
    let duration = Duration::from_micros(micros.unsigned_abs());
    if micros >= 0 {
        UNIX_EPOCH.checked_add(duration)
    } else {
        UNIX_EPOCH.checked_sub(duration)
    }
    .context("invalid stored source timestamp")
}
fn scope(value: &str) -> Result<Scope> {
    match value {
        "global" => Ok(Scope::Global),
        "project" => Ok(Scope::Project),
        _ => bail!("invalid stored scope"),
    }
}
// MySQL exposes TEXT as the BLOB wire type; distinguish UTF-8 metadata from binary content.
fn text(row: &AnyRow, index: usize) -> Result<String> {
    if let Ok(text) = row.try_get::<String, _>(index) {
        return Ok(text);
    }
    String::from_utf8(row.try_get::<Vec<u8>, _>(index)?)
        .context("stored SQL metadata is not valid UTF-8")
}
fn remote(row: &AnyRow) -> Result<RemoteResource> {
    Ok(RemoteResource {
        kind: parse_kind(row.try_get(0)?)?,
        path: text(row, 1)?,
        // Index pulls select NULL instead of the content.
        content: row.try_get::<Option<_>, _>(2)?.unwrap_or_default(),
        sha256: row.try_get(3)?,
        visibility: parse_visibility(row.try_get(4)?)?,
        author_email: row.try_get(5)?,
        modified_at: row
            .try_get::<Option<i64>, _>(6)?
            .map(system_time)
            .transpose()?,
        sync_version: row.try_get(7)?,
        size: 0,
    })
}

#[cfg(test)]
mod tests;
