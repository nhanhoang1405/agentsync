//! Older copies of synced files, and projects that never sync.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::SystemTime,
};

use anyhow::{Context, Result};

use super::{Database, Value, from_micros, micros, next};
use crate::model::{ResourceKind, Scope, sha256};

/// How many older copies of one file are kept.
const COPIES: usize = 10;
/// Bytes of an older copy shown before it is restored.
const PREVIEW: usize = 4000;

/// Identifies an archived file. Transcripts use their archive path with the
/// global scope, because a project and the global archive share them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileId {
    pub kind: ResourceKind,
    pub scope: Scope,
    /// Empty for global files.
    pub project_key: String,
    pub path: String,
}

/// A copy of a file that a sync replaced or deleted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileVersion {
    pub id: String,
    pub file: FileId,
    pub size: u64,
    pub saved_at: SystemTime,
    /// The start of the content.
    pub preview: String,
}

impl Database {
    /// Keep `content` as an older copy of `file`, dropping the oldest ones.
    /// Returns whether it was not kept yet.
    pub fn save_version(&mut self, author: &str, file: &FileId, content: &[u8]) -> Result<bool> {
        let digest = sha256(content);
        let id = sha256(&serde_json::to_vec(&(
            author,
            file.kind.as_str(),
            file.scope.as_str(),
            &file.project_key,
            &file.path,
            &digest,
        ))?);
        let now = micros(SystemTime::now())?;
        let known = "SELECT version_key FROM agentsync_file_versions WHERE version_key=?";
        let new = self.query(known, &[id.as_str().into()])?.is_empty();
        if new {
            self.execute(
                "INSERT INTO agentsync_file_versions(version_key,author_email,kind,scope,project_key,path,content,content_sha256,saved_at) VALUES (?,?,?,?,?,?,?,?,?)",
                &[
                    id.as_str().into(),
                    author.into(),
                    file.kind.as_str().into(),
                    file.scope.as_str().into(),
                    file.project_key.as_str().into(),
                    file.path.as_str().into(),
                    Value::Blob(content.to_vec()),
                    digest.as_str().into(),
                    now.into(),
                ],
            )
            .with_context(|| format!("could not keep the old copy of {}", file.path))?;
        } else {
            self.execute(
                "UPDATE agentsync_file_versions SET saved_at=? WHERE version_key=?",
                &[now.into(), id.as_str().into()],
            )?;
        }
        let saved = self.query(
            "SELECT version_key FROM agentsync_file_versions WHERE author_email=? AND kind=? AND scope=? AND project_key=? AND path=? ORDER BY saved_at DESC,version_key",
            &[
                author.into(),
                file.kind.as_str().into(),
                file.scope.as_str().into(),
                file.project_key.as_str().into(),
                file.path.as_str().into(),
            ],
        )?;
        for mut row in saved.into_iter().skip(COPIES) {
            self.execute(
                "DELETE FROM agentsync_file_versions WHERE version_key=?",
                &[next(&mut row)],
            )?;
        }
        Ok(new)
    }

    /// Older copies of one kind in one scope, newest first.
    pub fn versions(
        &mut self,
        author: &str,
        kind: ResourceKind,
        scope: Scope,
        project_key: &str,
    ) -> Result<Vec<FileVersion>> {
        self.query(
            &format!("SELECT version_key,path,length(content),substr(content,1,{PREVIEW}),saved_at FROM agentsync_file_versions WHERE author_email=? AND kind=? AND scope=? AND project_key=? ORDER BY saved_at DESC,version_key"),
            &[
                author.into(),
                kind.as_str().into(),
                scope.as_str().into(),
                project_key.into(),
            ],
        )?
        .into_iter()
        .map(|mut row| {
            Ok(FileVersion {
                id: next(&mut row).text()?,
                file: FileId {
                    kind,
                    scope,
                    project_key: project_key.to_owned(),
                    path: next(&mut row).text()?,
                },
                size: u64::try_from(next(&mut row).int()?)?,
                preview: String::from_utf8_lossy(&next(&mut row).bytes()?).into_owned(),
                saved_at: from_micros(next(&mut row).int()?)?,
            })
        })
        .collect()
    }

    /// Delete the older copies of the selected paths, because the files
    /// themselves are removed for good.
    pub(super) fn delete_versions(
        &mut self,
        author: &str,
        kind: ResourceKind,
        scope: Scope,
        project_key: &str,
        selected: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let saved = self.query(
            "SELECT version_key,path FROM agentsync_file_versions WHERE author_email=? AND kind=? AND scope=? AND project_key=?",
            &[
                author.into(),
                kind.as_str().into(),
                scope.as_str().into(),
                project_key.into(),
            ],
        )?;
        for mut row in saved {
            let id = next(&mut row);
            if selected(&next(&mut row).text()?) {
                self.execute(
                    "DELETE FROM agentsync_file_versions WHERE version_key=?",
                    &[id],
                )?;
            }
        }
        Ok(())
    }

    pub fn version_content(&mut self, author: &str, id: &str) -> Result<Vec<u8>> {
        self.query(
            "SELECT content FROM agentsync_file_versions WHERE author_email=? AND version_key=?",
            &[author.into(), id.into()],
        )?
        .pop()
        .map(|mut row| next(&mut row).bytes())
        .context("this old copy is no longer in the archive")?
    }

    /// The older copy of `file` with this digest, if it is still kept.
    pub fn version_with_digest(
        &mut self,
        author: &str,
        file: &FileId,
        digest: &str,
    ) -> Result<Option<Vec<u8>>> {
        self.query(
            "SELECT content FROM agentsync_file_versions WHERE author_email=? AND kind=? AND scope=? AND project_key=? AND path=? AND content_sha256=?",
            &[
                author.into(),
                file.kind.as_str().into(),
                file.scope.as_str().into(),
                file.project_key.as_str().into(),
                file.path.as_str().into(),
                digest.into(),
            ],
        )?
        .pop()
        .map(|mut row| next(&mut row).bytes())
        .transpose()
    }

    /// Keys and names of the projects `author` never syncs.
    pub fn excluded_projects(&mut self, author: &str) -> Result<BTreeMap<String, String>> {
        self.query(
            "SELECT project_key,name FROM agentsync_excluded_projects WHERE author_email=?",
            &[author.into()],
        )?
        .into_iter()
        .map(|mut row| Ok((next(&mut row).text()?, next(&mut row).text()?)))
        .collect()
    }

    pub fn set_project_excluded(
        &mut self,
        author: &str,
        key: &str,
        name: &str,
        excluded: bool,
    ) -> Result<()> {
        self.execute(
            "DELETE FROM agentsync_excluded_projects WHERE author_email=? AND project_key=?",
            &[author.into(), key.into()],
        )?;
        if excluded {
            self.execute(
                "INSERT INTO agentsync_excluded_projects(author_email,project_key,name) VALUES (?,?,?)",
                &[author.into(), key.into(), name.into()],
            )?;
        }
        Ok(())
    }

    /// Forget that a file was removed, because the archive holds it again.
    pub fn forget_removal(
        &mut self,
        author: &str,
        kind: ResourceKind,
        project_key: &str,
        name: &str,
    ) -> Result<()> {
        self.execute(
            "DELETE FROM agentsync_removed_resources WHERE author_email=? AND kind=? AND project_key=? AND name=?",
            &[
                author.into(),
                kind.as_str().into(),
                project_key.into(),
                name.into(),
            ],
        )?;
        Ok(())
    }

    /// Bring a version 1 archive to the current schema: its table rejects the
    /// newer kinds of files.
    pub(super) fn upgrade_schema(&mut self) -> Result<()> {
        if self.schema_versions()?.last() >= Some(&super::SCHEMA_VERSION) {
            return Ok(());
        }
        if let super::Backend::Portable(db) = &mut self.backend
            && db.is_mysql()
        {
            // MySQL commits every schema change; the steps can be repeated.
            db.widen_mysql_checks()?;
            return self.finish_upgrade();
        }
        self.begin()?;
        let upgraded = self.rebuild_resources();
        self.end(upgraded)
    }

    fn schema_versions(&mut self) -> Result<BTreeSet<i64>> {
        self.query("SELECT version FROM agentsync_schema", &[])?
            .into_iter()
            .map(|mut row| next(&mut row).int())
            .collect()
    }

    fn finish_upgrade(&mut self) -> Result<()> {
        self.execute(
            "UPDATE agentsync_schema SET version=?",
            &[super::SCHEMA_VERSION.into()],
        )?;
        Ok(())
    }

    /// SQLite cannot change a constraint, so copy the rows into a new table.
    fn rebuild_resources(&mut self) -> Result<()> {
        // Another device may have finished while this one waited for the lock.
        if self.schema_versions()?.last() >= Some(&super::SCHEMA_VERSION) {
            return Ok(());
        }
        const COLUMNS: &str = "resource_key,agent,kind,scope,project_key,path,content,content_sha256,visibility,author_email,source_modified_at,sync_version,created_at,updated_at";
        let create = |db: &mut Self| -> Result<()> {
            for statement in super::SQLITE_SCHEMA
                .split(';')
                .filter(|sql| !sql.trim().is_empty())
            {
                db.execute(statement, &[])?;
            }
            Ok(())
        };
        self.execute(
            "ALTER TABLE agentsync_resources RENAME TO agentsync_resources_v1",
            &[],
        )?;
        create(self)?;
        self.execute(
            &format!("INSERT INTO agentsync_resources({COLUMNS}) SELECT {COLUMNS} FROM agentsync_resources_v1"),
            &[],
        )?;
        self.execute("DROP TABLE agentsync_resources_v1", &[])?;
        // The renamed table held the index names until now.
        create(self)?;
        self.finish_upgrade()
    }
}
