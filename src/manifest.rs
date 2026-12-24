//! What this device last agreed on with an archive.
//!
//! Comparing a file with the copy both sides last shared tells which side
//! changed it, or deleted it. Times alone cannot tell a deletion from a file
//! that has not arrived yet.

use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    config::{config_path, redact_database_url},
    model::{ResourceKind, Scope, SyncContext, sha256},
};

#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct Manifest {
    /// Digest of each file when it last matched the archive.
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// Checkouts seen on this device and their project, kept after a checkout is
    /// deleted because its sessions stay.
    #[serde(default)]
    checkouts: BTreeMap<String, String>,
    #[serde(skip)]
    path: PathBuf,
    /// This device has not synced documents with this archive before.
    #[serde(skip)]
    pub first_sync: bool,
}

fn file_key(context: &SyncContext, kind: ResourceKind, path: &str) -> String {
    // Checkouts of one project differ, so the record belongs to the checkout.
    let root = match context.scope {
        Scope::Global => "".into(),
        Scope::Project => context.project_root.to_string_lossy(),
    };
    format!("{kind}\n{root}\n{path}")
}

impl Manifest {
    pub fn load(database_url: &str) -> Result<Self> {
        let target = sha256(redact_database_url(database_url).as_bytes());
        let path = config_path()?
            .with_file_name("synced-files")
            .join(format!("{}.json", &target[..24]));
        Self::load_from(path)
    }

    fn load_from(path: PathBuf) -> Result<Self> {
        let content = match fs::read(&path) {
            Ok(content) => Some(content),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", path.display()));
            }
        };
        // An unreadable record counts as a first sync, which keeps old copies.
        let known = content.and_then(|content| serde_json::from_slice::<Self>(&content).ok());
        Ok(Self {
            first_sync: known.is_none(),
            path,
            ..known.unwrap_or_default()
        })
    }

    /// Call only after the database transaction committed.
    pub fn save(&self) -> Result<()> {
        let parent = self.path.parent().context("sync record has no parent")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(&serde_json::to_vec(self)?)?;
        temporary
            .persist(&self.path)
            .with_context(|| format!("could not replace {}", self.path.display()))?;
        Ok(())
    }

    pub fn synced(&self, context: &SyncContext, kind: ResourceKind, path: &str) -> Option<&str> {
        self.files
            .get(&file_key(context, kind, path))
            .map(String::as_str)
    }

    pub fn set(&mut self, context: &SyncContext, kind: ResourceKind, path: &str, digest: &str) {
        self.files
            .insert(file_key(context, kind, path), digest.to_owned());
    }

    pub fn forget(&mut self, context: &SyncContext, kind: ResourceKind, path: &str) {
        self.files.remove(&file_key(context, kind, path));
    }

    /// Paths of one kind recorded for this checkout.
    pub fn paths(&self, context: &SyncContext, kind: ResourceKind) -> Vec<String> {
        let prefix = file_key(context, kind, "");
        self.files
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(key, _)| key[prefix.len()..].to_owned())
            .collect()
    }

    pub fn remember_checkout(&mut self, root: &Path, project_key: &str) {
        self.checkouts
            .insert(root.to_string_lossy().into_owned(), project_key.to_owned());
    }

    pub fn checkouts(&self) -> impl Iterator<Item = (&Path, &str)> {
        self.checkouts
            .iter()
            .map(|(root, key)| (Path::new(root), key.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(scope: Scope, root: &str) -> SyncContext {
        SyncContext {
            scope,
            project_root: root.into(),
            project_key: "key".into(),
        }
    }

    #[test]
    fn records_are_kept_per_checkout_and_kind() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("synced-files/a.json");
        let mut manifest = Manifest::load_from(path.clone()).unwrap();
        assert!(manifest.first_sync);
        let (one, two) = (
            context(Scope::Project, "/work/app"),
            context(Scope::Project, "/work/app-two"),
        );
        manifest.set(&one, ResourceKind::Memory, "memory/a.md", "aa");
        manifest.set(&one, ResourceKind::Memory, "memory/b.md", "bb");
        manifest.set(&two, ResourceKind::Memory, "memory/a.md", "cc");
        manifest.set(&one, ResourceKind::Instructions, "CLAUDE.md", "dd");
        manifest.remember_checkout(Path::new("/work/app"), "key");
        manifest.save().unwrap();

        let mut manifest = Manifest::load_from(path.clone()).unwrap();
        assert!(!manifest.first_sync);
        assert_eq!(
            manifest.paths(&one, ResourceKind::Memory),
            ["memory/a.md", "memory/b.md"]
        );
        assert_eq!(
            manifest.synced(&two, ResourceKind::Memory, "memory/a.md"),
            Some("cc")
        );
        manifest.forget(&one, ResourceKind::Memory, "memory/a.md");
        assert_eq!(
            manifest.synced(&one, ResourceKind::Memory, "memory/a.md"),
            None
        );
        assert_eq!(
            manifest.checkouts().collect::<Vec<_>>(),
            [(Path::new("/work/app"), "key")]
        );

        fs::write(&path, "not json").unwrap();
        assert!(Manifest::load_from(path).unwrap().first_sync);
    }
}
