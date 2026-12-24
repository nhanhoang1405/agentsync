//! Periodic, terminal-independent sync.

use std::{
    fs::{self, File},
    io::ErrorKind,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use fs2::FileExt;

use crate::{
    config::{Config, config_path, open_lock},
    schedule, service, tui,
};

const DETACHED_ENV: &str = "AGENTSYNC_BACKGROUND_CHILD";
const OVERRIDE_ENV: &str = "AGENTSYNC_BACKGROUND_URL";
/// How often the worker looks at the clock. Short enough to catch up soon
/// after the device wakes from sleep.
const CHECK: Duration = Duration::from_secs(30);
/// How long to wait for a running sync when handing over to another worker.
#[cfg(target_os = "linux")]
const STOP_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub fn enabled() -> bool {
    std::env::var("AGENTSYNC_BACKGROUND").as_deref() != Ok("off")
}

pub fn start(database_url: Option<&str>) -> Result<()> {
    let config = config_path()?;
    let _control = control_lock(&config)?;
    let lock = open_lock(&config.with_file_name("background.lock"))?;
    if !try_lock(&lock)? {
        return Ok(());
    }
    clear_stop(&config.with_file_name("background.stop"))?;
    let log = tempfile::NamedTempFile::new_in(
        config.parent().context("background config has no parent")?,
    )?
    .persist(config.with_file_name("background.log"))
    .context("could not open background log")?;
    drop(lock);

    let mut command =
        Command::new(std::env::current_exe().context("could not locate AgentSync executable")?);
    command
        .arg("background")
        .env(DETACHED_ENV, "1")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if let Some(url) = database_url {
        command.env(OVERRIDE_ENV, url);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // setsid is async-signal-safe and detaches the child from the controlling terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(DETACHED_PROCESS);
    }
    let mut child = command.spawn().context("could not start background sync")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let probe = open_lock(&config.with_file_name("background.lock"))?;
        if !try_lock(&probe)? {
            break;
        }
        if child.try_wait()?.is_some() {
            bail!("background worker exited during startup; see background.log");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("background worker did not start; see background.log");
        }
        drop(probe);
        thread::sleep(Duration::from_millis(10));
    }
    // Reap a worker that exits while the TUI stays open.
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn stop() -> Result<bool> {
    let config = config_path()?;
    let _control = control_lock(&config)?;
    let lock = open_lock(&config.with_file_name("background.lock"))?;
    let running = !try_lock(&lock)?;
    File::create(config.with_file_name("background.stop"))
        .context("could not request background sync to stop")?;
    Ok(running)
}

/// Whether a worker is running for this config directory.
pub fn running() -> Result<bool> {
    Ok(!try_lock(&open_lock(
        &config_path()?.with_file_name("background.lock"),
    )?)?)
}

/// Stop the worker and wait for a sync in progress to finish.
#[cfg(target_os = "linux")]
pub fn stop_and_wait() -> Result<()> {
    if !stop()? {
        return Ok(());
    }
    let deadline = Instant::now() + STOP_TIMEOUT;
    while running()? {
        if Instant::now() >= deadline {
            bail!("the background worker is still syncing; try again later");
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub fn run(database_url: Option<&str>) -> Result<()> {
    let detached = std::env::var(DETACHED_ENV).as_deref() == Ok("1");
    let override_url = detached.then(|| std::env::var(OVERRIDE_ENV).ok()).flatten();
    let load = || match database_url.or(override_url.as_deref()) {
        Some(url) => Ok(Config::from_url(url.to_owned()).with_environment_certificate()),
        None => Config::load(),
    };
    load()?.validate()?;

    let config = config_path()?;
    let control = if detached {
        None
    } else {
        Some(control_lock(&config)?)
    };
    let lock = open_lock(&config.with_file_name("background.lock"))?;
    if detached {
        FileExt::lock_exclusive(&lock).context("could not lock background sync")?;
    } else if !try_lock(&lock)? {
        return Ok(());
    }
    let stop = config.with_file_name("background.stop");
    if !detached {
        clear_stop(&stop)?;
    }
    drop(control);
    // A broken config counts as due so that the sync reports it in the log.
    let due = || {
        load().map_or(true, |config| {
            schedule::load(&config.database_url)
                .remaining(SystemTime::now())
                .is_zero()
        })
    };
    run_loop(CHECK, schedule::RETRY, &stop, due, || {
        match load().and_then(|config| service::sync_all(&config)) {
            Ok(result) => println!("{}", tui::summary(&result)),
            Err(error) => eprintln!("agentsync: background sync failed: {error:#}"),
        }
    });
    Ok(())
}

fn control_lock(config: &Path) -> Result<File> {
    let lock = open_lock(&config.with_file_name("background.control"))?;
    FileExt::lock_exclusive(&lock).context("could not lock background controls")?;
    Ok(lock)
}

fn clear_stop(stop: &Path) -> Result<()> {
    match fs::remove_file(stop) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("could not clear previous background stop request"),
    }
}

/// Sync whenever `due` says so. `pause` separates two attempts even if their
/// outcome could not be saved.
fn run_loop(
    check: Duration,
    pause: Duration,
    stop: &Path,
    due: impl Fn() -> bool,
    mut sync: impl FnMut(),
) {
    let mut next_check = Instant::now();
    while stop.parent().is_some_and(Path::is_dir) && !stop.exists() {
        let remaining = next_check.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            thread::sleep(remaining.min(Duration::from_secs(1)));
        } else if due() {
            sync();
            next_check = Instant::now() + pause;
        } else {
            next_check = Instant::now() + check;
        }
    }
}

fn try_lock(file: &File) -> Result<bool> {
    match FileExt::try_lock_exclusive(file) {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(false)
        }
        Err(error) => Err(error).context("could not lock background sync"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_syncs_only_when_due_until_stopped() {
        let directory = tempfile::tempdir().unwrap();
        let stop = directory.path().join("stop");
        let checks = std::cell::Cell::new(0);
        let mut runs = Vec::new();
        let tick = Duration::from_millis(2);
        let due = || {
            checks.set(checks.get() + 1);
            checks.get() % 3 == 0
        };
        run_loop(tick, tick, &stop, due, || {
            runs.push(checks.get());
            if runs.len() == 2 {
                File::create(&stop).unwrap();
            }
        });
        assert_eq!(runs, [3, 6]);
    }

    #[test]
    fn worker_lock_is_released_when_owner_exits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lock");
        let first = open_lock(&path).unwrap();
        let second = open_lock(&path).unwrap();
        assert!(try_lock(&first).unwrap());
        assert!(!try_lock(&second).unwrap());
        drop(first);
        assert!(try_lock(&second).unwrap());
    }
}
