//! Filesystem helpers shared by resource discovery and restore.

use std::{
    fs,
    fs::{FileTimes, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use chrono::DateTime;
use serde_json::Value;
use walkdir::{DirEntry, WalkDir};

use super::{Discovery, WriteOutcome};
use crate::model::{LocalResource, RemoteResource, ResourceKind, sha256, system_times_match};

const MAX_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) fn collect_tree<DirectoryFilter, FileFilter>(
    base: &Path,
    prefix: &Path,
    kind: ResourceKind,
    discovery: &mut Discovery,
    directory_filter: DirectoryFilter,
    file_filter: FileFilter,
) -> Result<()>
where
    DirectoryFilter: Fn(&DirEntry) -> bool,
    FileFilter: Fn(&Path) -> bool,
{
    if !base
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        return Ok(());
    }

    for entry in WalkDir::new(base)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !entry.file_type().is_dir() || directory_filter(entry))
    {
        let entry = entry.with_context(|| format!("could not walk {}", base.display()))?;
        if !entry.file_type().is_file() || entry.path_is_symlink() || !file_filter(entry.path()) {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(base)
            .context("discovered file escaped its resource root")?;
        let path = slash_path(&prefix.join(relative))?;
        collect_file(entry.path(), path, kind, discovery)?;
    }
    Ok(())
}

pub(crate) fn collect_file(
    source: &Path,
    path: String,
    kind: ResourceKind,
    discovery: &mut Discovery,
) -> Result<()> {
    crate::operation::check()?;
    let metadata = source
        .metadata()
        .with_context(|| format!("could not inspect {}", source.display()))?;
    if metadata.len() > MAX_RESOURCE_BYTES {
        discovery.warnings.push(format!(
            "Skipped {} because it is larger than 64 MiB.",
            source.display()
        ));
        return Ok(());
    }
    let content = fs::read(source)
        .with_context(|| format!("could not read resource {}", source.display()))?;
    let modified_at = metadata
        .modified()
        .with_context(|| format!("could not read modification time for {}", source.display()))?;
    discovery.resources.push(LocalResource {
        kind,
        path,
        content,
        source: source.to_path_buf(),
        modified_at,
    });
    Ok(())
}

pub(crate) fn write_file(
    destination: &Path,
    resource: &RemoteResource,
    desired_modified_at: Option<SystemTime>,
) -> Result<WriteOutcome> {
    let metadata_needs_update = desired_modified_at.is_some_and(|desired| {
        fs::metadata(destination)
            .and_then(|metadata| metadata.modified())
            .map_or(true, |current| !system_times_match(current, desired))
    });
    let outcome = match fs::read(destination) {
        Ok(existing) if sha256(&existing) == resource.sha256 => WriteOutcome::Unchanged,
        Ok(_) => WriteOutcome::Updated,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => WriteOutcome::Created,
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", destination.display()));
        }
    };
    if outcome != WriteOutcome::Unchanged {
        crate::operation::before_write(destination)?;
        atomic_write(destination, &resource.content, desired_modified_at)?;
        crate::operation::written(destination, &resource.sha256);
    } else if metadata_needs_update && let Some(modified_at) = desired_modified_at {
        crate::operation::before_write(destination)?;
        set_modified_at(destination, modified_at)?;
        crate::operation::written(destination, &resource.sha256);
        return Ok(WriteOutcome::MetadataUpdated);
    }
    Ok(outcome)
}

pub(crate) fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
}

pub(crate) fn slash_path(path: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => parts.push(
                value
                    .to_str()
                    .context("resource path contains non-UTF-8 characters")?,
            ),
            _ => bail!("resource path must be relative and normalized"),
        }
    }
    Ok(parts.join("/"))
}

pub(crate) fn session_cwd(path: &Path) -> Option<PathBuf> {
    let Ok(file) = fs::File::open(path) else {
        return None;
    };
    let reader = BufReader::new(file).take(512 * 1024);
    for line in reader.lines().take(32).flatten() {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(cwd) = value.get("cwd").and_then(Value::as_str) {
            return Some(PathBuf::from(cwd));
        }
    }
    None
}

pub(crate) fn path_is_within(candidate: &Path, root: &Path) -> bool {
    let candidate =
        crate::project::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    candidate.starts_with(root)
}

pub(crate) fn latest_history_timestamp(content: &[u8]) -> Option<SystemTime> {
    std::str::from_utf8(content)
        .ok()?
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|value| {
            value
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339)
                .or_else(|| value.get("ts").and_then(Value::as_i64).and_then(parse_unix))
        })
        .max()
}

fn parse_rfc3339(value: &str) -> Option<SystemTime> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(SystemTime::from)
}

fn parse_unix(value: i64) -> Option<SystemTime> {
    if value < 0 {
        return None;
    }
    if value >= 1_000_000_000_000 {
        let seconds = u64::try_from(value / 1_000).ok()?;
        let milliseconds = u64::try_from(value % 1_000).ok()?;
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds) + Duration::from_millis(milliseconds))
    } else {
        UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(value).ok()?))
    }
}

pub(crate) fn reject_symlink_ancestors(root: &Path, destination: &Path) -> Result<()> {
    let relative = destination.strip_prefix(root).with_context(|| {
        format!(
            "destination {} escaped {}",
            destination.display(),
            root.display()
        )
    })?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!("refusing to write through symlink {}", current.display())
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not inspect {}", current.display()));
            }
        }
    }
    Ok(())
}

fn atomic_write(path: &Path, content: &[u8], modified_at: Option<SystemTime>) -> Result<()> {
    let parent = path
        .parent()
        .context("destination has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("could not create {}", parent.display()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("could not create a temporary file in {}", parent.display()))?;
    temporary
        .write_all(content)
        .with_context(|| format!("could not write a temporary file in {}", parent.display()))?;
    // A replaced file keeps its permissions; the temporary one is private.
    #[cfg(unix)]
    if let Ok(metadata) = fs::metadata(path) {
        temporary
            .as_file()
            .set_permissions(metadata.permissions())
            .with_context(|| format!("could not keep the permissions of {}", path.display()))?;
    }
    if let Some(modified_at) = modified_at {
        temporary
            .as_file()
            .set_times(FileTimes::new().set_modified(modified_at))
            .with_context(|| {
                format!("could not set the modification time for {}", path.display())
            })?;
    }
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("could not replace {}", path.display()))?;
    Ok(())
}

fn set_modified_at(path: &Path, modified_at: SystemTime) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("could not open {} to restore its timestamp", path.display()))?
        .set_times(FileTimes::new().set_modified(modified_at))
        .with_context(|| format!("could not restore modification time for {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Visibility;

    #[test]
    fn project_history_matching_respects_path_boundaries() {
        assert!(path_is_within(
            Path::new("/work/app/src"),
            Path::new("/work/app")
        ));
        assert!(!path_is_within(
            Path::new("/work/application"),
            Path::new("/work/app")
        ));
    }

    #[test]
    fn platform_paths_are_stored_with_forward_slashes() {
        assert_eq!(
            slash_path(Path::new("skills/reviewer/SKILL.md")).unwrap(),
            "skills/reviewer/SKILL.md"
        );
    }

    #[test]
    fn restored_files_keep_and_repair_source_modification_time() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("projects/p/session.jsonl");
        let modified_at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let content = b"{\"timestamp\":\"2023-11-14T22:13:20Z\"}\n".to_vec();
        let resource = RemoteResource {
            kind: ResourceKind::Histories,
            path: "claude/projects/p/session.jsonl".to_owned(),
            sha256: sha256(&content),
            content,
            visibility: Visibility::Private,
            author_email: "author@example.com".to_owned(),
            sync_version: 1,
            size: 0,
            modified_at: Some(modified_at),
        };

        assert_eq!(
            write_file(&destination, &resource, Some(modified_at)).unwrap(),
            WriteOutcome::Created
        );
        assert!(system_times_match(
            destination.metadata().unwrap().modified().unwrap(),
            modified_at
        ));

        set_modified_at(&destination, modified_at + Duration::from_secs(60)).unwrap();
        assert_eq!(
            write_file(&destination, &resource, Some(modified_at)).unwrap(),
            WriteOutcome::MetadataUpdated
        );
        assert!(system_times_match(
            destination.metadata().unwrap().modified().unwrap(),
            modified_at
        ));
    }

    #[test]
    fn legacy_histories_use_the_latest_embedded_timestamp() {
        let content = concat!(
            "{\"timestamp\":\"2023-11-14T22:13:20Z\"}\n",
            "{\"timestamp\":\"2023-11-14T22:14:20.250Z\"}\n"
        );
        let expected = parse_rfc3339("2023-11-14T22:14:20.250Z").unwrap();
        assert_eq!(latest_history_timestamp(content.as_bytes()), Some(expected));

        let numeric = b"{\"ts\":1700000120}\n";
        assert_eq!(
            latest_history_timestamp(numeric),
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_120))
        );
    }
}
