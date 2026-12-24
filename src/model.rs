//! Shared domain types used by the terminal app, agent adapters, and database layer.

use std::{
    fmt,
    path::PathBuf,
    str::FromStr,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Global,
    Project,
}

impl Scope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceKind {
    Skills,
    Histories,
    /// `CLAUDE.md` and `AGENTS.md` instruction files.
    Instructions,
    /// Notes sessions keep about a project.
    Memory,
    /// Settings, subagents, commands and similar user configuration.
    Config,
}

impl ResourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skills => "skills",
            Self::Histories => "histories",
            Self::Instructions => "instructions",
            Self::Memory => "memory",
            Self::Config => "config",
        }
    }

    /// The visibility a file is stored with. Some kinds are never shared.
    pub fn visibility(self, requested: Visibility) -> Visibility {
        match self {
            Self::Histories | Self::Memory | Self::Config => Visibility::Private,
            Self::Skills | Self::Instructions => requested,
        }
    }
}

impl fmt::Display for ResourceKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ResourceKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "skills" => Ok(Self::Skills),
            "histories" => Ok(Self::Histories),
            "instructions" => Ok(Self::Instructions),
            "memory" => Ok(Self::Memory),
            "config" => Ok(Self::Config),
            _ => bail!("unknown resource kind `{value}`"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ResourceSelection {
    Skills,
    Histories,
    Instructions,
    Memory,
    Config,
    #[default]
    All,
}

impl ResourceSelection {
    pub fn includes(self, kind: ResourceKind) -> bool {
        self == Self::All
            || matches!(
                (self, kind),
                (Self::Skills, ResourceKind::Skills)
                    | (Self::Histories, ResourceKind::Histories)
                    | (Self::Instructions, ResourceKind::Instructions)
                    | (Self::Memory, ResourceKind::Memory)
                    | (Self::Config, ResourceKind::Config)
            )
    }

    pub fn exact(self) -> Option<ResourceKind> {
        match self {
            Self::Skills => Some(ResourceKind::Skills),
            Self::Histories => Some(ResourceKind::Histories),
            Self::Instructions => Some(ResourceKind::Instructions),
            Self::Memory => Some(ResourceKind::Memory),
            Self::Config => Some(ResourceKind::Config),
            Self::All => None,
        }
    }
}

impl From<ResourceKind> for ResourceSelection {
    fn from(kind: ResourceKind) -> Self {
        match kind {
            ResourceKind::Skills => Self::Skills,
            ResourceKind::Histories => Self::Histories,
            ResourceKind::Instructions => Self::Instructions,
            ResourceKind::Memory => Self::Memory,
            ResourceKind::Config => Self::Config,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Public,
    #[default]
    Private,
}

impl Visibility {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

impl fmt::Display for Visibility {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Visibility {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "public" => Ok(Self::Public),
            "private" => Ok(Self::Private),
            _ => bail!("unknown visibility `{value}`"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SyncContext {
    pub scope: Scope,
    pub project_root: PathBuf,
    pub project_key: String,
}

impl SyncContext {
    pub fn database_project_key(&self) -> &str {
        match self.scope {
            Scope::Global => "",
            Scope::Project => &self.project_key,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LocalResource {
    pub kind: ResourceKind,
    pub path: String,
    pub content: Vec<u8>,
    pub source: PathBuf,
    pub modified_at: SystemTime,
}

impl LocalResource {
    pub fn sha256(&self) -> String {
        sha256(&self.content)
    }
}

#[derive(Clone, Debug)]
pub struct RemoteResource {
    pub kind: ResourceKind,
    pub path: String,
    pub content: Vec<u8>,
    pub sha256: String,
    pub visibility: Visibility,
    pub author_email: String,
    pub sync_version: i64,
    /// Size of the stored content; only pulls set it, also without the content.
    pub size: u64,
    /// Original filesystem modification time. `None` denotes a legacy row.
    pub modified_at: Option<SystemTime>,
}

impl RemoteResource {
    pub fn verify(&self) -> Result<()> {
        if sha256(&self.content) != self.sha256 {
            bail!(
                "downloaded resource {} failed its integrity check",
                self.path
            );
        }
        Ok(())
    }
}

/// Which rows and columns a pull returns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rows<'a> {
    /// Every file with its content.
    Full,
    /// Every file with empty content, to compare hashes without a download.
    Index,
    /// One file with its content.
    File(&'a str),
}

impl<'a> Rows<'a> {
    pub(crate) fn path(self) -> Option<&'a str> {
        match self {
            Self::File(path) => Some(path),
            Self::Full | Self::Index => None,
        }
    }
}

/// A remote resource together with the scope that identifies its database row.
#[derive(Clone, Debug)]
pub struct StoredResource {
    pub scope: Scope,
    pub project_key: String,
    pub resource: RemoteResource,
}

#[derive(Clone, Debug)]
pub struct StoredSkillVersionResource {
    pub scope: Scope,
    pub project_key: String,
    pub skill_name: String,
    pub version: i64,
    pub created_at: String,
    pub resource: RemoteResource,
}

#[derive(Clone, Debug)]
pub struct StoredResourceState {
    pub scope: Scope,
    pub project_key: String,
    pub path: String,
    pub sha256: String,
    pub modified_at: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncStatus {
    Newer,
    Older,
    Synced,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceSummary {
    pub kind: ResourceKind,
    pub scope: Scope,
    pub project_key: String,
    pub path: String,
    pub size: i64,
    pub visibility: Visibility,
    pub author_email: String,
    pub updated_at: String,
    pub sync_version: i64,
}

pub fn sha256(content: &[u8]) -> String {
    hex::encode(Sha256::digest(content))
}

pub fn skill_path_parts(path: &str) -> Option<(&str, &str)> {
    path.strip_prefix("skills/")
        .or_else(|| path.strip_prefix(".claude/skills/"))?
        .split_once('/')
}

/// The Claude session a transcript or its companion file belongs to.
pub fn session_id(path: &str) -> Option<&str> {
    let (_, rest) = path.strip_prefix("claude/projects/")?.split_once('/')?;
    let session = match rest.split_once('/') {
        Some((directory, _)) => directory,
        None => rest.strip_suffix(".jsonl")?,
    };
    (!session.is_empty()).then_some(session)
}

pub fn skill_name(path: &str) -> Option<&str> {
    skill_path_parts(path).map(|(name, _)| name)
}

/// Postgres stores timestamps with microsecond precision, while filesystems may
/// expose nanoseconds. Treat sub-millisecond differences as equivalent.
pub fn system_times_match(left: SystemTime, right: SystemTime) -> bool {
    left.duration_since(right)
        .or_else(|_| right.duration_since(left))
        .is_ok_and(|difference| difference <= Duration::from_millis(1))
}

/// Reject absolute paths and traversal before a remote path reaches the filesystem.
pub fn validate_relative_path(path: &str) -> Result<()> {
    let parsed = std::path::Path::new(path);
    if path.is_empty() || parsed.is_absolute() || path.contains('\0') {
        bail!("unsafe resource path `{path}`");
    }

    for component in parsed.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            bail!("unsafe resource path `{path}`");
        }
    }
    Ok(())
}

pub fn parse_kind(value: &str) -> Result<ResourceKind> {
    value
        .parse()
        .with_context(|| format!("invalid resource kind `{value}`"))
}

pub fn parse_visibility(value: &str) -> Result<Visibility> {
    value
        .parse()
        .with_context(|| format!("invalid visibility `{value}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_kinds_are_stored_as_private() {
        let stored = |kind: ResourceKind| kind.visibility(Visibility::Public);
        for kind in [
            ResourceKind::Histories,
            ResourceKind::Memory,
            ResourceKind::Config,
        ] {
            assert_eq!(stored(kind), Visibility::Private);
            assert_eq!(kind.as_str().parse::<ResourceKind>().unwrap(), kind);
        }
        assert_eq!(stored(ResourceKind::Skills), Visibility::Public);
    }

    #[test]
    fn session_ids_cover_transcripts_and_companion_files() {
        assert_eq!(
            session_id("claude/projects/-home-app/abc.jsonl"),
            Some("abc")
        );
        assert_eq!(
            session_id("claude/projects/-home-app/abc/subagents/agent-1.jsonl"),
            Some("abc")
        );
        assert_eq!(session_id("claude/history.jsonl"), None);
        assert_eq!(session_id("claude/projects/-home-app/notes.txt"), None);
    }

    #[test]
    fn remote_paths_cannot_escape_the_destination() {
        for invalid in ["", "../secret", "/etc/passwd", "a/../../b", "./file"] {
            assert!(validate_relative_path(invalid).is_err(), "{invalid}");
        }
        assert!(validate_relative_path("skills/review/SKILL.md").is_ok());
    }

    #[test]
    fn filesystem_timestamp_comparison_allows_database_precision_loss() {
        let original = SystemTime::UNIX_EPOCH + Duration::from_nanos(1_234_567_890);
        let database = SystemTime::UNIX_EPOCH + Duration::from_micros(1_234_567);
        assert!(system_times_match(original, database));
        assert!(!system_times_match(
            original,
            database + Duration::from_secs(1)
        ));
    }

    #[test]
    fn skill_paths_support_global_and_project_locations() {
        assert_eq!(
            skill_path_parts("skills/review/SKILL.md"),
            Some(("review", "SKILL.md"))
        );
        assert_eq!(
            skill_path_parts(".claude/skills/review/references/checks.md"),
            Some(("review", "references/checks.md"))
        );
        assert_eq!(skill_path_parts(".agents/skills/review/SKILL.md"), None);
        assert_eq!(skill_path_parts("CLAUDE.md"), None);
    }
}
