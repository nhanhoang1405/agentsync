//! When this device last synced, and when the next background sync is due.
//!
//! Times are wall-clock seconds saved to disk, so restarts and sleep count
//! towards the interval and an overdue sync runs as soon as the worker can.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{config_path, redact_database_url};

pub const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// Wait after a failed sync before trying again.
pub const RETRY: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Status {
    /// The database these times belong to, without its password.
    target: String,
    pub synced_at: Option<u64>,
    /// Set while the newest attempt failed.
    pub failed_at: Option<u64>,
    pub error: Option<String>,
}

fn status_path() -> Result<PathBuf> {
    Ok(config_path()?.with_file_name("sync-status.json"))
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The saved status for this database; empty for a database not synced yet.
pub fn load(database_url: &str) -> Status {
    status_path()
        .map(|path| load_from(&path, database_url))
        .unwrap_or_default()
}

fn load_from(path: &Path, database_url: &str) -> Status {
    let target = redact_database_url(database_url);
    fs::read(path)
        .ok()
        .and_then(|content| serde_json::from_slice::<Status>(&content).ok())
        .filter(|status| status.target == target)
        .unwrap_or(Status {
            target,
            ..Status::default()
        })
}

/// Remember how a full sync ended.
pub fn record(database_url: &str, error: Option<&anyhow::Error>) -> Result<()> {
    let path = status_path()?;
    let status = load_from(&path, database_url).after(SystemTime::now(), error);
    let parent = path.parent().context("sync status has no parent")?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&serde_json::to_vec(&status)?)?;
    temporary
        .persist(&path)
        .with_context(|| format!("could not replace {}", path.display()))?;
    Ok(())
}

impl Status {
    fn after(mut self, now: SystemTime, error: Option<&anyhow::Error>) -> Self {
        let now = seconds(now);
        match error {
            None => (self.synced_at, self.failed_at, self.error) = (Some(now), None, None),
            Some(error) => {
                (self.failed_at, self.error) = (Some(now), Some(format!("{error:#}")));
            }
        }
        self
    }

    /// Time left until the next sync, zero when one is due.
    pub fn remaining(&self, now: SystemTime) -> Duration {
        let now = seconds(now);
        let (since, wait) = match (self.failed_at, self.synced_at) {
            (Some(failed), _) => (failed, RETRY),
            (None, Some(synced)) => (synced, INTERVAL),
            (None, None) => return Duration::ZERO,
        };
        // A time in the future means the clock was corrected; do not wait for it.
        match now.checked_sub(since) {
            Some(elapsed) => wait.saturating_sub(Duration::from_secs(elapsed)),
            None => Duration::ZERO,
        }
    }

    /// One line for the status bar. `running` tells whether a worker will act on it.
    pub fn describe(&self, now: SystemTime, running: bool) -> String {
        let ago = |then: u64| span(Duration::from_secs(seconds(now).saturating_sub(then)));
        let last = match (self.failed_at, self.synced_at) {
            (Some(failed), _) => format!("Sync failed {} ago", ago(failed)),
            (None, Some(synced)) => format!("Synced {} ago", ago(synced)),
            (None, None) => "Not synced yet".into(),
        };
        let remaining = self.remaining(now);
        let next = match (running, remaining.is_zero()) {
            (false, _) => "background sync off".into(),
            (true, true) => "next due now".into(),
            (true, false) => format!("next in {}", span(remaining)),
        };
        format!("{last}, {next}")
    }
}

/// A short form such as `5m`, `3h` or `2d`.
pub(crate) fn span(duration: Duration) -> String {
    let minutes = duration.as_secs() / 60;
    match minutes {
        0 => "<1m".into(),
        1..60 => format!("{minutes}m"),
        60..2880 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1440),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "postgres://me:secret@localhost/archive";

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn a_sync_is_due_six_hours_after_the_last_success_or_soon_after_a_failure() {
        let never = Status::default();
        assert_eq!(never.remaining(at(1_000)), Duration::ZERO);

        let synced = never.after(at(1_000), None);
        assert_eq!(synced.remaining(at(1_000)), INTERVAL);
        assert_eq!(
            synced.remaining(at(1_000 + 60)),
            INTERVAL - Duration::from_secs(60)
        );
        // Sleeping or restarting past the deadline leaves it overdue.
        assert_eq!(synced.remaining(at(1_000 + 7 * 3600)), Duration::ZERO);
        // A clock set back must not postpone the next sync.
        assert_eq!(synced.remaining(at(10)), Duration::ZERO);

        let failed = synced.after(at(50_000), Some(&anyhow::anyhow!("offline")));
        assert_eq!(failed.synced_at, Some(1_000));
        assert_eq!(failed.remaining(at(50_000)), RETRY);
        assert_eq!(failed.remaining(at(50_000) + RETRY), Duration::ZERO);
        let recovered = failed.after(at(51_000), None);
        assert_eq!((recovered.failed_at, recovered.error), (None, None));
    }

    #[test]
    fn the_status_line_names_the_last_and_next_sync() {
        let synced = Status::default().after(at(0), None);
        assert_eq!(
            synced.describe(at(2 * 3600), true),
            "Synced 2h ago, next in 4h"
        );
        assert_eq!(
            synced.describe(at(90), false),
            "Synced 1m ago, background sync off"
        );
        let failed = synced.after(at(7 * 3600), Some(&anyhow::anyhow!("offline")));
        assert_eq!(
            failed.describe(at(7 * 3600 + 180), true),
            "Sync failed 3m ago, next in 12m"
        );
        assert_eq!(
            Status::default().describe(at(0), true),
            "Not synced yet, next due now"
        );
    }

    #[test]
    fn a_status_belongs_to_one_database_and_never_stores_its_password() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sync-status.json");
        let status = load_from(&path, URL).after(at(5), None);
        let saved = serde_json::to_string(&status).unwrap();
        assert!(!saved.contains("secret"), "{saved}");
        fs::write(&path, saved).unwrap();
        assert_eq!(load_from(&path, URL).synced_at, Some(5));
        assert_eq!(
            load_from(&path, "postgres://me:secret@localhost/other").synced_at,
            None
        );
    }
}
