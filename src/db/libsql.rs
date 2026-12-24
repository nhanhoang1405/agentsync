//! Remote libSQL/Turso storage using the official HTTP client and SQLite schema.
use super::{AGENT, ListFilter, url::libsql_connection, value::Value as Shared};
use crate::model::{
    LocalResource, RemoteResource, ResourceKind, ResourceSummary, Rows, Scope, StoredResource,
    SyncContext, Visibility, parse_kind, parse_visibility, validate_relative_path,
};
use anyhow::{Context, Result, bail};
use libsql::params::IntoParams;
use libsql::{Connection, Row, Value, params};
use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::runtime::{Builder, Runtime};

pub(super) struct LibsqlDatabase {
    connection: Connection,
    _database: libsql::Database,
    runtime: Runtime,
    stream: Arc<tokio::sync::Mutex<StreamState>>,
    heartbeat: Option<tokio::task::JoinHandle<()>>,
}

struct StreamState {
    last_request: Instant,
    failure: Option<String>,
}
impl LibsqlDatabase {
    pub fn connect(url: &str) -> Result<Self> {
        let (url, token) = libsql_connection(url)?;
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let database = runtime
            .block_on(libsql::Builder::new_remote(url, token).build())
            .context("could not initialize the libSQL client")?;
        let connection = database
            .connect()
            .context("could not open a libSQL connection")?;
        let db = Self {
            connection,
            _database: database,
            runtime,
            stream: Arc::new(tokio::sync::Mutex::new(StreamState {
                last_request: Instant::now(),
                failure: None,
            })),
            heartbeat: None,
        };
        db.ping().context("could not connect to Turso/libSQL; check the URL and set TURSO_AUTH_TOKEN or add ?authToken=... to the URL if authentication is required")?;
        Ok(db)
    }
    fn run<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        self.with_stream(async {
            tokio::time::timeout(Duration::from_secs(30), operation)
                .await
                .context("libSQL operation timed out; remote changes may already have committed")?
        })
    }
    fn with_stream<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        self.runtime.block_on(async {
            let mut stream = self.stream.lock().await;
            if let Some(error) = &stream.failure {
                bail!("{error}");
            }
            let result = operation.await;
            stream.last_request = Instant::now();
            result
        })
    }

    pub fn migrate(&mut self) -> Result<()> {
        self.run(async {
            self.connection
                .execute(
                    "CREATE TABLE IF NOT EXISTS agentsync_schema (version BIGINT PRIMARY KEY)",
                    (),
                )
                .await?;
            let versions =
                rows(&self.connection, "SELECT version FROM agentsync_schema", ()).await?;
            for row in &versions {
                if !(1..=super::SCHEMA_VERSION).contains(&integer(row, 0)?) {
                    bail!("unsupported AgentSync SQL schema version; database was not migrated");
                }
            }
            for statement in super::SQLITE_SCHEMA
                .split(';')
                .filter(|sql| !sql.trim().is_empty())
            {
                self.connection
                    .execute(statement, ())
                    .await
                    .context("could not initialize AgentSync libSQL schema")?;
            }
            if versions.is_empty() {
                self.connection
                    .execute(
                        "INSERT INTO agentsync_schema(version) VALUES (?)",
                        [super::SCHEMA_VERSION],
                    )
                    .await?;
            }
            Ok(())
        })
    }
    pub fn author_identity(&mut self) -> Result<String> {
        self.run(async {
            let users = rows(&self.connection,"SELECT email FROM agentsync_users WHERE database_role='libsql' ORDER BY email",()).await?;
            match users.as_slice() {
                [row] => text(row,0),
                [] => Ok("libsql@remote".into()),
                _ => bail!("multiple authors use this libSQL archive; keep your existing config.toml to select the original identity"),
            }
        })
    }
    pub fn register_user(&mut self, email: &str) -> Result<()> {
        self.run(async {
            let now = timestamp(SystemTime::now())?;
            self.connection.execute("INSERT INTO agentsync_users(email,database_role,created_at,last_seen_at) VALUES (?,'libsql',?,?) ON CONFLICT(email) DO NOTHING",params![email,now,now]).await?;
            let users = rows(&self.connection,"SELECT database_role FROM agentsync_users WHERE email=?",[email]).await?;
            let row = users.first().context("could not register libSQL author")?;
            if text(row,0)? != "libsql" { bail!("author {email} is already registered with a different SQL login"); }
            self.connection.execute("UPDATE agentsync_users SET last_seen_at=? WHERE email=? AND database_role='libsql'",params![now,email]).await?;
            Ok(())
        })
    }
    pub fn push_with_visibility(
        &mut self,
        author: &str,
        context: &SyncContext,
        resources: &[(&LocalResource, Visibility)],
    ) -> Result<usize> {
        self.begin_sync()?;
        let result = self.write_batch(author, context, resources);
        if result.is_ok() {
            self.command("COMMIT")?;
        } else {
            self.command("ROLLBACK")?;
        }
        result
    }
    pub fn begin_sync(&mut self) -> Result<()> {
        self.command("BEGIN IMMEDIATE")?;
        let connection = self.connection.clone();
        let stream = self.stream.clone();
        self.heartbeat = Some(self.runtime.spawn(async move {
            loop {
                let interval = Duration::from_secs(2);
                tokio::time::sleep(interval).await;
                let mut stream = stream.lock().await;
                if stream.last_request.elapsed() < interval {
                    continue;
                }
                let result = request(connection.execute("SELECT 1", ())).await;
                if let Err(error) = result {
                    stream.failure =
                        Some(format!("libSQL transaction keepalive failed: {error:#}"));
                    return;
                }
                if connection.is_autocommit() {
                    stream.failure =
                        Some("libSQL ended the transaction before sync finished".into());
                    return;
                }
                stream.last_request = Instant::now();
            }
        }));
        Ok(())
    }
    pub fn record_project(&mut self, author: &str, key: &str, name: &str) -> Result<()> {
        self.run(async {self.connection.execute("INSERT INTO agentsync_session_projects(author_email,project_key,name) VALUES (?,?,?) ON CONFLICT(author_email,project_key) DO NOTHING",params![author,key,name]).await?; Ok(())})?;
        Ok(())
    }
    pub fn projects(&mut self, viewer: &str) -> Result<Vec<super::ProjectRow>> {
        self.with_stream(async {
            rows(&self.connection, super::HISTORY_PROJECTS, [viewer])
                .await?
                .iter()
                .map(|r| {
                    Ok((
                        text(r, 0)?,
                        text(r, 1)?,
                        text(r, 2)?,
                        text(r, 3)?,
                        integer(r, 4)?,
                    ))
                })
                .collect()
        })
    }
    pub fn set_project_public(&mut self, author: &str, key: &str, public: bool) -> Result<()> {
        let sql = if public {
            "INSERT INTO agentsync_public_projects(author_email,project_key) VALUES (?,?) ON CONFLICT(author_email,project_key) DO NOTHING"
        } else {
            "DELETE FROM agentsync_public_projects WHERE author_email=? AND project_key=?"
        };
        self.run(async {
            self.connection.execute(sql, params![author, key]).await?;
            Ok(())
        })?;
        Ok(())
    }
    pub fn resource_paths(
        &mut self,
        author: &str,
        kind: ResourceKind,
    ) -> Result<Vec<super::ResourceLocation>> {
        self.with_stream(async {
            rows(&self.connection, "SELECT scope,project_key,path FROM agentsync_resources WHERE author_email=? AND agent=? AND kind=?",
                params![author, AGENT, kind.as_str()]).await?
                .iter()
                .map(|row| Ok((scope(row, 0)?, text(row, 1)?, text(row, 2)?)))
                .collect()
        })
    }
    pub fn session_files(&mut self, author: &str) -> Result<Vec<super::SessionFileRow>> {
        self.with_stream(async {
            rows(&self.connection, "SELECT scope,project_key,path,COALESCE(source_modified_at,updated_at) FROM agentsync_resources WHERE author_email=? AND agent=? AND kind=?",
                params![author, AGENT, ResourceKind::Histories.as_str()]).await?
                .iter()
                .map(|row| Ok((scope(row, 0)?, text(row, 1)?, text(row, 2)?, integer(row, 3)?)))
                .collect()
        })
    }
    pub fn delete_resources(
        &mut self,
        author: &str,
        kind: ResourceKind,
        rows: &[super::ResourceLocation],
    ) -> Result<usize> {
        self.with_stream(async {
            let mut deleted = 0;
            for (row_scope, key, path) in rows {
                crate::operation::check()?;
                deleted += request(self.connection.execute("DELETE FROM agentsync_resources WHERE author_email=? AND agent=? AND kind=? AND scope=? AND project_key=? AND path=?",
                    params![author, AGENT, kind.as_str(), row_scope.as_str(), key.clone(), path.clone()])).await?;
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
        self.with_stream(async {
            for table in ["agentsync_session_projects", "agentsync_public_projects"] {
                request(self.connection.execute(
                    &format!("DELETE FROM {table} WHERE author_email=? AND project_key=?"),
                    params![author, key],
                ))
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
        self.with_stream(async {
            for (key, name) in names {
                request(self.connection.execute(
                    "INSERT INTO agentsync_removed_resources(author_email,kind,project_key,name,removed_at) VALUES (?,?,?,?,?) ON CONFLICT(author_email,kind,project_key,name) DO UPDATE SET removed_at=excluded.removed_at",
                    params![author, kind.as_str(), key.clone(), name.clone(), removed_at],
                ))
                .await?;
            }
            Ok(())
        })
    }
    pub fn removals(&mut self, author: &str) -> Result<Vec<super::RemovalRow>> {
        self.with_stream(async {
            rows(&self.connection, "SELECT kind,project_key,name,removed_at FROM agentsync_removed_resources WHERE author_email=?", [author]).await?
                .iter()
                .map(|row| Ok((text(row, 0)?, text(row, 1)?, text(row, 2)?, integer(row, 3)?)))
                .collect()
        })
    }
    pub fn execute(&mut self, sql: &str, values: &[Shared]) -> Result<u64> {
        self.with_stream(async { request(self.connection.execute(sql, bound(values))).await })
    }
    pub fn query(&mut self, sql: &str, values: &[Shared]) -> Result<Vec<Vec<Shared>>> {
        self.with_stream(async {
            rows(&self.connection, sql, bound(values))
                .await?
                .iter()
                .map(|row| {
                    (0..row.column_count())
                        .map(|column| {
                            Ok(match row.get_value(column)? {
                                Value::Text(text) => Shared::Text(text),
                                Value::Integer(number) => Shared::Int(number),
                                Value::Blob(bytes) => Shared::Blob(bytes),
                                Value::Null => Shared::Null,
                                Value::Real(_) => bail!("unexpected libSQL number"),
                            })
                        })
                        .collect()
                })
                .collect()
        })
    }
    pub fn command(&mut self, sql: &str) -> Result<()> {
        // Stop between requests so the heartbeat can never open a new stream after commit.
        if let Some(heartbeat) = self.heartbeat.take() {
            let mut stream = self.runtime.block_on(self.stream.lock());
            heartbeat.abort();
            if let Some(error) = stream.failure.take()
                && sql == "COMMIT"
            {
                bail!("{error}");
            }
        }
        self.run(async {
            self.connection.execute(sql, ()).await?;
            Ok(())
        })?;
        Ok(())
    }
    pub fn write_batch(
        &mut self,
        author: &str,
        context: &SyncContext,
        resources: &[(&LocalResource, Visibility)],
    ) -> Result<usize> {
        // Validate the full batch before opening the remote write transaction.
        for (resource, _) in resources {
            crate::operation::check()?;
            validate_relative_path(&resource.path)?;
        }
        self.with_stream(async {
            let transaction = &self.connection;
                for (resource,requested) in resources {
                    let visibility = resource.kind.visibility(*requested);
                    let key = super::resource_key(author, resource.kind.as_str(), context.scope.as_str(), context.database_project_key(), &resource.path)?;
                    let now = timestamp(SystemTime::now())?;
                    request(transaction.execute("INSERT INTO agentsync_resources(resource_key,agent,kind,scope,project_key,path,content,content_sha256,visibility,author_email,source_modified_at,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(resource_key) DO UPDATE SET content=excluded.content,content_sha256=excluded.content_sha256,visibility=excluded.visibility,source_modified_at=excluded.source_modified_at,sync_version=agentsync_resources.sync_version+1,updated_at=excluded.updated_at",
                        params![key,AGENT,resource.kind.as_str(),context.scope.as_str(),context.database_project_key(),resource.path.clone(),resource.content.clone(),resource.sha256(),visibility.as_str(),author,timestamp(resource.modified_at)?,now,now])).await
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
        self.with_stream(async {
            let data = self::rows(
                &self.connection,
                &query,
                params![
                    AGENT,
                    context.scope.as_str(),
                    context.database_project_key(),
                    kind.map(ResourceKind::as_str),
                    kind.map(ResourceKind::as_str),
                    author,
                    rows.path(),
                    rows.path(),
                    viewer
                ],
            )
            .await?;
            data.iter()
                .map(|row| {
                    Ok(RemoteResource {
                        size: u64::try_from(integer(row, 8)?)?,
                        ..remote(row)?
                    })
                })
                .collect()
        })
    }
    pub fn resources(&mut self, viewer: &str, kind: ResourceKind) -> Result<Vec<StoredResource>> {
        self.with_stream(async {
            let data = rows(&self.connection,"SELECT kind,path,content,content_sha256,visibility,author_email,source_modified_at,sync_version,scope,project_key FROM agentsync_resources WHERE agent=? AND kind=? AND (visibility='public' OR author_email=?) ORDER BY author_email,scope,project_key,path",params![AGENT,kind.as_str(),viewer]).await?;
            data.iter().map(|row| Ok(StoredResource {scope:scope(row,8)?,project_key:text(row,9)?,resource:remote(row)?})).collect()
        })
    }
    pub fn list(&mut self, filter: ListFilter<'_>) -> Result<Vec<ResourceSummary>> {
        self.with_stream(async {
            let data = rows(&self.connection,"SELECT kind,scope,project_key,path,length(content),visibility,author_email,updated_at,sync_version FROM agentsync_resources WHERE agent=? AND (visibility='public' OR author_email=?) AND (? IS NULL OR scope=?) AND (? IS NULL OR kind=?) AND (? IS NULL OR project_key=?) AND (? IS NULL OR visibility=?) AND (? IS NULL OR author_email=?) ORDER BY updated_at DESC,author_email,path",
                params![AGENT,filter.viewer_email,filter.scope.map(Scope::as_str),filter.scope.map(Scope::as_str),filter.kind.map(ResourceKind::as_str),filter.kind.map(ResourceKind::as_str),filter.project_key,filter.project_key,filter.visibility.map(Visibility::as_str),filter.visibility.map(Visibility::as_str),filter.author,filter.author]).await?;
            data.iter().map(|row| {
                let date = chrono::DateTime::from_timestamp_micros(integer(row,7)?).context("invalid stored update timestamp")?;
                Ok(ResourceSummary {kind:parse_kind(&text(row,0)?)?,scope:scope(row,1)?,project_key:text(row,2)?,path:text(row,3)?,size:integer(row,4)?,visibility:parse_visibility(&text(row,5)?)?,author_email:text(row,6)?,updated_at:date.format("%Y-%m-%d %H:%M:%S").to_string(),sync_version:integer(row,8)?})
            }).collect()
        })
    }
    pub fn ping(&self) -> Result<String> {
        self.run(async {
            rows(&self.connection, "SELECT 1", ()).await?;
            Ok("libSQL/Turso".into())
        })
    }
}
fn bound(values: &[Shared]) -> Vec<Value> {
    values
        .iter()
        .map(|value| match value {
            Shared::Text(text) => Value::Text(text.clone()),
            Shared::Int(number) => Value::Integer(*number),
            Shared::Blob(bytes) => Value::Blob(bytes.clone()),
            Shared::Null => Value::Null,
        })
        .collect()
}
// Bound each network wait while allowing large transfers to keep making progress.
async fn request<T>(operation: impl Future<Output = libsql::Result<T>>) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(30), operation)
        .await
        .context("libSQL request timed out; remote changes may already have committed")?
        .map_err(Into::into)
}
async fn rows(connection: &Connection, sql: &str, params: impl IntoParams) -> Result<Vec<Row>> {
    let mut cursor = request(connection.query(sql, params)).await?;
    let mut rows = Vec::new();
    while let Some(row) = request(cursor.next()).await? {
        rows.push(row);
    }
    Ok(rows)
}
fn text(row: &Row, column: i32) -> Result<String> {
    match row.get_value(column)? {
        Value::Text(text) => Ok(text),
        _ => bail!("invalid libSQL text metadata in column {column}"),
    }
}
fn integer(row: &Row, column: i32) -> Result<i64> {
    match row.get_value(column)? {
        Value::Integer(number) => Ok(number),
        _ => bail!("invalid libSQL integer metadata in column {column}"),
    }
}
fn scope(row: &Row, column: i32) -> Result<Scope> {
    match text(row, column)?.as_str() {
        "global" => Ok(Scope::Global),
        "project" => Ok(Scope::Project),
        _ => bail!("invalid libSQL scope"),
    }
}
fn timestamp(time: SystemTime) -> Result<i64> {
    let micros = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_micros() as i128,
        Err(e) => -(e.duration().as_micros() as i128),
    };
    i64::try_from(micros).context("timestamp is outside the supported SQL range")
}
fn remote(row: &Row) -> Result<RemoteResource> {
    let content = match row.get_value(2)? {
        Value::Blob(content) => content,
        // Index pulls select NULL instead of the content.
        Value::Null => Vec::new(),
        _ => bail!("invalid libSQL resource content"),
    };
    let modified_at = match row.get_value(6)? {
        Value::Null => None,
        Value::Integer(micros) => {
            let duration = Duration::from_micros(micros.unsigned_abs());
            Some(
                if micros >= 0 {
                    UNIX_EPOCH.checked_add(duration)
                } else {
                    UNIX_EPOCH.checked_sub(duration)
                }
                .context("invalid stored source timestamp")?,
            )
        }
        _ => bail!("invalid libSQL source timestamp"),
    };
    Ok(RemoteResource {
        kind: parse_kind(&text(row, 0)?)?,
        path: text(row, 1)?,
        content,
        sha256: text(row, 3)?,
        visibility: parse_visibility(&text(row, 4)?)?,
        author_email: text(row, 5)?,
        modified_at,
        sync_version: integer(row, 7)?,
        size: 0,
    })
}

#[cfg(test)]
mod tests;
