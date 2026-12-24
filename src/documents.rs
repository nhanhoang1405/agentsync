//! Two-way sync of small text files: instructions, memory and configuration.
//!
//! Each side is compared with the copy both last shared, so a change on one side
//! never loses to an older file with a newer date. Every replaced or deleted
//! copy is kept in the archive and can be restored.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::SystemTime,
};

use anyhow::{Result, bail};

use crate::{
    db::{Database, FileId, Removal, removal_name},
    exclusion::Excluded,
    manifest::Manifest,
    merge,
    model::{
        LocalResource, RemoteResource, ResourceKind, Rows, Scope, SyncContext, Visibility, sha256,
    },
    operation,
    service::SyncResult,
    workspace::{Workspace, synced_by_an_earlier_version},
};

/// The memory index. Every device adds entries to it, so it is always merged.
const MEMORY_INDEX: &str = "memory/MEMORY.md";

/// State shared by the steps of one sync.
pub(crate) struct Run<'a> {
    pub workspace: &'a Workspace,
    pub author: &'a str,
    pub manifest: Manifest,
    pub excluded: Excluded,
    pub removals: Vec<Removal>,
}

/// What happened to a file that is missing from the archive.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Gone {
    /// It was never there, or nobody removed it on purpose.
    Unknown,
    /// Its author removed it from the archive only.
    Removed,
    /// It was deleted on another device.
    Deleted,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Skip,
    Keep,
    Upload,
    Download,
    Merge,
    DeleteLocal,
    DeleteRemote,
}

/// Digests of a file on both sides and of the copy they last shared.
#[derive(Clone, Copy, Debug)]
struct State<'a> {
    local: Option<&'a str>,
    remote: Option<&'a str>,
    base: Option<&'a str>,
    /// The local file is newer than the archived copy or its removal.
    local_is_newer: bool,
    gone: Gone,
    /// Local deletions reach the archive.
    deletes: bool,
    merges: bool,
    /// Without a shared copy the archive wins, unless an earlier version synced
    /// this file and its date still means something.
    dated: bool,
}

fn decide(state: State<'_>) -> Step {
    match (state.local, state.remote) {
        (None, None) => Step::Skip,
        (Some(local), Some(remote)) if local == remote => Step::Keep,
        (Some(local), None) => match state.gone {
            Gone::Unknown => Step::Upload,
            Gone::Deleted if state.base == Some(local) => Step::DeleteLocal,
            // An edit survives a deletion the device did not know about.
            Gone::Deleted if state.base.is_some() => Step::Upload,
            _ if state.local_is_newer => Step::Upload,
            _ => Step::Skip,
        },
        (None, Some(remote)) if state.deletes && state.base == Some(remote) => Step::DeleteRemote,
        (None, Some(_)) => Step::Download,
        (Some(local), Some(remote)) => match state.base {
            Some(base) if base == local => Step::Download,
            Some(base) if base == remote => Step::Upload,
            _ if state.merges => Step::Merge,
            None if !state.dated => Step::Download,
            _ if state.local_is_newer => Step::Upload,
            _ => Step::Download,
        },
    }
}

fn deletion_name(path: &str) -> String {
    format!("deleted:{}", removal_name(path))
}

fn file_id(context: &SyncContext, kind: ResourceKind, path: &str) -> FileId {
    FileId {
        kind,
        scope: context.scope,
        project_key: context.database_project_key().to_owned(),
        path: path.to_owned(),
    }
}

impl Run<'_> {
    pub fn refuse_excluded(&self, context: &SyncContext) -> Result<()> {
        if context.scope == Scope::Project && self.excluded.project(&context.project_key) {
            bail!("This project never syncs. Select it in History and press F9 to change that.");
        }
        Ok(())
    }

    fn removal(&self, context: &SyncContext, kind: ResourceKind, name: &str) -> Option<SystemTime> {
        self.removals
            .iter()
            .find(|removal| {
                removal.kind == kind
                    && removal.project_key == context.database_project_key()
                    && removal.name == name
            })
            .map(|removal| removal.removed_at)
    }

    /// Sync the files of one kind in both directions.
    pub fn sync(
        &mut self,
        database: &mut Database,
        context: &SyncContext,
        kind: ResourceKind,
    ) -> Result<SyncResult> {
        let mut result = SyncResult::default();
        let local: BTreeMap<_, _> = self
            .workspace
            .discover(context, kind.into())?
            .into_iter()
            .map(|file| (file.path.clone(), file))
            .collect();
        let remote: BTreeMap<_, _> = database
            .pull(self.author, self.author, context, Some(kind), Rows::Index)?
            .into_iter()
            .filter(|row| !self.workspace.tracked_by_git(context, kind, &row.path))
            .map(|row| (row.path.clone(), row))
            .collect();
        // A missing folder is an accident or a new checkout, not a decision
        // about every file in it.
        let deletes = kind == ResourceKind::Memory && !local.is_empty();
        let dated = self.manifest.first_sync
            && kind == ResourceKind::Instructions
            && context.scope == Scope::Project
            && synced_by_an_earlier_version();
        for path in local.keys().chain(remote.keys()).collect::<BTreeSet<_>>() {
            operation::check()?;
            let (mine, theirs) = (local.get(path), remote.get(path));
            if mine.is_none()
                && theirs.is_some_and(|row| self.workspace.is_out_of_reach(context, row))
            {
                continue;
            }
            let digest = mine.map(LocalResource::sha256);
            let deleted_at = self.removal(context, kind, &deletion_name(path));
            let removed_at = self.removal(context, kind, &removal_name(path));
            let other_side = match theirs {
                Some(row) => row.modified_at,
                None => deleted_at.max(removed_at),
            };
            let step = decide(State {
                local: digest.as_deref(),
                remote: theirs.map(|row| row.sha256.as_str()),
                base: self.manifest.synced(context, kind, path),
                local_is_newer: mine.is_some_and(|file| Some(file.modified_at) > other_side),
                gone: match (deleted_at, removed_at) {
                    (None, None) => Gone::Unknown,
                    (deleted, removed) if deleted > removed => Gone::Deleted,
                    _ => Gone::Removed,
                },
                deletes,
                merges: path == MEMORY_INDEX,
                dated,
            });
            self.apply(
                database,
                context,
                kind,
                path,
                step,
                mine,
                theirs,
                &mut result,
            )?;
        }
        for path in self.manifest.paths(context, kind) {
            if !local.contains_key(&path) && !remote.contains_key(&path) {
                self.manifest.forget(context, kind, &path);
            }
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply(
        &mut self,
        database: &mut Database,
        context: &SyncContext,
        kind: ResourceKind,
        path: &str,
        step: Step,
        mine: Option<&LocalResource>,
        theirs: Option<&RemoteResource>,
        result: &mut SyncResult,
    ) -> Result<()> {
        let base = self.manifest.synced(context, kind, path).map(str::to_owned);
        // Both sides hold changes the other has not seen.
        let conflict = |file: &LocalResource, row: &RemoteResource| {
            base.as_deref() != Some(&row.sha256) && base != Some(file.sha256())
        };
        match (step, mine, theirs) {
            (Step::Keep, _, Some(row)) => {
                self.manifest.set(context, kind, path, &row.sha256);
                result.unchanged += 1;
            }
            (Step::Upload, Some(file), _) => {
                if let Some(row) = theirs {
                    result.kept += usize::from(conflict(file, row));
                }
                self.upload(database, context, file, theirs, result)?;
            }
            (Step::Download, _, Some(row)) => {
                if let Some(file) = mine {
                    result.kept += usize::from(conflict(file, row));
                }
                let row = database.fetch(self.author, context, row)?;
                self.download(database, context, &row, mine, result)?;
            }
            (Step::Merge, Some(file), Some(row)) => {
                let row = database.fetch(self.author, context, row)?;
                let shared = match &base {
                    Some(digest) => {
                        let id = file_id(context, kind, path);
                        database.version_with_digest(self.author, &id, digest)?
                    }
                    None => None,
                };
                let content = merge::index(shared.as_deref(), &file.content, &row.content);
                let digest = sha256(&content);
                let modified_at = SystemTime::now();
                if digest != file.sha256() {
                    let merged = RemoteResource {
                        content: content.clone(),
                        sha256: digest.clone(),
                        modified_at: Some(modified_at),
                        ..row.clone()
                    };
                    self.download(database, context, &merged, mine, result)?;
                }
                if digest != row.sha256 {
                    let merged = LocalResource {
                        content,
                        modified_at,
                        ..file.clone()
                    };
                    self.upload(database, context, &merged, Some(&row), result)?;
                }
            }
            (Step::DeleteLocal, Some(file), _) => {
                let id = file_id(context, kind, path);
                database.save_version(self.author, &id, &file.content)?;
                operation::remove_file(&file.source)?;
                self.manifest.forget(context, kind, path);
                result.deleted += 1;
            }
            (Step::DeleteRemote, _, Some(row)) => {
                // A file that exists but was left out, such as a huge one, stays.
                let destination = self.workspace.destination(context, row)?;
                if destination.symlink_metadata().is_err() {
                    self.delete_remote(database, context, row)?;
                    result.deleted += 1;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Store a local file, keeping the copy it replaces.
    pub fn upload(
        &mut self,
        database: &mut Database,
        context: &SyncContext,
        file: &LocalResource,
        previous: Option<&RemoteResource>,
        result: &mut SyncResult,
    ) -> Result<()> {
        let digest = file.sha256();
        if let Some(row) = previous.filter(|row| row.sha256 != digest) {
            let row = database.fetch(self.author, context, row)?;
            row.verify()?;
            let id = file_id(context, file.kind, &file.path);
            database.save_version(self.author, &id, &row.content)?;
        }
        let visibility = previous.map_or(Visibility::Private, |row| row.visibility);
        result.uploaded +=
            database.push_with_visibility(self.author, context, &[(file, visibility)])?;
        self.forget_removals(database, context, file.kind, &file.path)?;
        self.manifest.set(context, file.kind, &file.path, &digest);
        Ok(())
    }

    /// Write an archived file, keeping the local copy it replaces.
    pub fn download(
        &mut self,
        database: &mut Database,
        context: &SyncContext,
        row: &RemoteResource,
        replaced: Option<&LocalResource>,
        result: &mut SyncResult,
    ) -> Result<()> {
        row.verify()?;
        if let Some(file) = replaced.filter(|file| file.sha256() != row.sha256) {
            let id = file_id(context, file.kind, &file.path);
            database.save_version(self.author, &id, &file.content)?;
        }
        result.record(self.workspace.write(context, row)?);
        // Another author's file is a local change to this author's archive.
        if row.author_email == self.author {
            self.manifest.set(context, row.kind, &row.path, &row.sha256);
        }
        Ok(())
    }

    fn delete_remote(
        &mut self,
        database: &mut Database,
        context: &SyncContext,
        row: &RemoteResource,
    ) -> Result<()> {
        let content = database.fetch(self.author, context, row)?.content;
        let id = file_id(context, row.kind, &row.path);
        database.save_version(self.author, &id, &content)?;
        let location = (context.scope, id.project_key.clone(), row.path.clone());
        database.delete_files(self.author, row.kind, &[location])?;
        // Other devices delete their copy when they see this.
        let removal = Removal {
            kind: row.kind,
            project_key: id.project_key,
            name: deletion_name(&row.path),
            removed_at: SystemTime::now(),
        };
        database.record_removal(
            self.author,
            removal.kind,
            &removal.project_key,
            &removal.name,
            removal.removed_at,
        )?;
        // A second clone on this device must see it as well.
        self.removals.retain(|other| {
            (other.kind, &other.project_key, &other.name)
                != (removal.kind, &removal.project_key, &removal.name)
        });
        self.removals.push(removal);
        self.manifest.forget(context, row.kind, &row.path);
        Ok(())
    }

    /// A stored file is no longer removed or deleted.
    fn forget_removals(
        &mut self,
        database: &mut Database,
        context: &SyncContext,
        kind: ResourceKind,
        path: &str,
    ) -> Result<()> {
        let key = context.database_project_key();
        for name in [removal_name(path), deletion_name(path)] {
            if self.removal(context, kind, &name).is_none() {
                continue;
            }
            database.forget_removal(self.author, kind, key, &name)?;
            self.removals.retain(|removal| {
                (removal.kind, removal.project_key.as_str(), &removal.name) != (kind, key, &name)
            });
        }
        Ok(())
    }
}

/// Put an older copy back into the archive. The next sync writes it to disk.
pub(crate) fn restore(
    database: &mut Database,
    author: &str,
    context: &SyncContext,
    file: &FileId,
    content: Vec<u8>,
) -> Result<()> {
    let current = database
        .pull(
            author,
            author,
            context,
            Some(file.kind),
            Rows::File(&file.path),
        )?
        .pop();
    if let Some(row) = &current {
        database.save_version(author, file, &row.content)?;
    }
    let restored = LocalResource {
        kind: file.kind,
        path: file.path.clone(),
        content,
        source: Default::default(),
        modified_at: SystemTime::now(),
    };
    let visibility = current.map_or(Visibility::Private, |row| row.visibility);
    database.push_with_visibility(author, context, &[(&restored, visibility)])?;
    for name in [removal_name(&file.path), deletion_name(&file.path)] {
        database.forget_removal(author, file.kind, context.database_project_key(), &name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEW: State<'static> = State {
        local: None,
        remote: None,
        base: None,
        local_is_newer: false,
        gone: Gone::Unknown,
        deletes: false,
        merges: false,
        dated: false,
    };

    #[test]
    fn a_change_on_one_side_wins_whatever_the_dates_say() {
        for local_is_newer in [false, true] {
            let state = State {
                local: Some("a"),
                remote: Some("b"),
                local_is_newer,
                ..NEW
            };
            let changed = |base| decide(State { base, ..state });
            assert_eq!(changed(Some("a")), Step::Download);
            assert_eq!(changed(Some("b")), Step::Upload);
            // Changed on both sides: the newest copy wins.
            let newest = if local_is_newer {
                Step::Upload
            } else {
                Step::Download
            };
            assert_eq!(changed(Some("old")), newest);
            // First sync: the archive wins, except for files an earlier version synced.
            assert_eq!(changed(None), Step::Download);
            assert_eq!(
                decide(State {
                    dated: true,
                    ..state
                }),
                newest
            );
            for base in [None, Some("old")] {
                let merges = State {
                    base,
                    merges: true,
                    ..state
                };
                assert_eq!(decide(merges), Step::Merge);
            }
        }
    }

    #[test]
    fn deletions_reach_the_other_side_only_for_unchanged_files() {
        let missing_here = |base, deletes| {
            decide(State {
                remote: Some("a"),
                base,
                deletes,
                ..NEW
            })
        };
        assert_eq!(missing_here(Some("a"), true), Step::DeleteRemote);
        assert_eq!(missing_here(Some("a"), false), Step::Download);
        assert_eq!(missing_here(Some("old"), true), Step::Download);
        assert_eq!(missing_here(None, true), Step::Download);

        let missing_there = |base, gone, local_is_newer| {
            decide(State {
                local: Some("a"),
                base,
                gone,
                local_is_newer,
                ..NEW
            })
        };
        assert_eq!(missing_there(None, Gone::Unknown, false), Step::Upload);
        assert_eq!(missing_there(Some("a"), Gone::Unknown, false), Step::Upload);
        assert_eq!(
            missing_there(Some("a"), Gone::Deleted, true),
            Step::DeleteLocal
        );
        assert_eq!(
            missing_there(Some("old"), Gone::Deleted, false),
            Step::Upload
        );
        // A stale copy on a device that never synced must not come back.
        assert_eq!(missing_there(None, Gone::Deleted, false), Step::Skip);
        assert_eq!(missing_there(None, Gone::Deleted, true), Step::Upload);
        // Removing a file from the archive leaves local copies alone.
        assert_eq!(missing_there(Some("a"), Gone::Removed, false), Step::Skip);
        assert_eq!(missing_there(Some("a"), Gone::Removed, true), Step::Upload);
    }
}
