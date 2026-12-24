//! Start the background worker at login: a systemd user service on Linux and
//! a scheduled task on Windows.

#[cfg(any(target_os = "linux", windows))]
use std::process::Command;

use anyhow::Result;
#[cfg(any(target_os = "linux", windows))]
use anyhow::{Context, bail};

#[cfg(any(target_os = "linux", windows))]
use crate::{
    background,
    config::{Config, config_path},
};

/// The worker reads the saved connection at login, when no shell environment exists.
#[cfg(any(target_os = "linux", windows))]
fn require_saved_connection() -> Result<()> {
    if !config_path()?.is_file() {
        bail!(
            "open agentsync and connect to a database first; autostart uses the saved connection"
        );
    }
    Config::load()?.validate()
}

#[cfg(any(target_os = "linux", windows))]
fn run(command: &mut Command) -> Result<()> {
    let output = command
        .output()
        .with_context(|| format!("could not run {}", command.get_program().display()))?;
    if !output.status.success() {
        bail!(
            "{} failed: {}",
            command.get_program().display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod platform {
    use std::{env, ffi::OsString, fs, path::PathBuf};

    use super::*;

    const UNIT: &str = "agentsync.service";
    /// Locations the worker must agree on with the shell that enabled it.
    /// Credentials are left out: unit files are not private.
    const FORWARDED: [&str; 3] = [
        "CLAUDE_CONFIG_DIR",
        "XDG_CONFIG_HOME",
        "AGENTSYNC_TLS_CA_CERT",
    ];

    fn unit_path() -> Result<PathBuf> {
        Ok(directories::BaseDirs::new()
            .context("could not locate the user home directory")?
            .config_dir()
            .join("systemd/user")
            .join(UNIT))
    }

    fn quoted(value: &str) -> String {
        format!(
            "\"{}\"",
            value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%")
        )
    }

    pub(super) fn unit(executable: &str, environment: &[(&str, String)]) -> String {
        let environment: String = environment
            .iter()
            .map(|(name, value)| format!("Environment={}\n", quoted(&format!("{name}={value}"))))
            .collect();
        format!(
            "[Unit]\nDescription=AgentSync background sync\n\n[Service]\nExecStart={} background\n{environment}Restart=on-failure\nRestartSec=60\n\n[Install]\nWantedBy=default.target\n",
            quoted(executable).replace('$', "$$")
        )
    }

    fn systemctl(arguments: &[&str]) -> Result<()> {
        run(Command::new("systemctl").arg("--user").args(arguments))
    }

    pub fn enable() -> Result<()> {
        require_saved_connection()?;
        let text = |value: OsString| {
            value
                .into_string()
                .map_err(|value| anyhow::anyhow!("{} is not valid UTF-8", value.display()))
        };
        let executable = text(env::current_exe()?.into_os_string())?;
        let environment = FORWARDED
            .into_iter()
            .filter_map(|name| Some((name, env::var_os(name).filter(|value| !value.is_empty())?)))
            .map(|(name, value)| Ok((name, text(value)?)))
            .collect::<Result<Vec<_>>>()?;
        let path = unit_path()?;
        fs::create_dir_all(path.parent().context("unit has no parent")?)?;
        fs::write(&path, unit(&executable, &environment))
            .with_context(|| format!("could not write {}", path.display()))?;
        systemctl(&["daemon-reload"])?;
        // Hand over from a worker the TUI started; only one can hold the lock.
        background::stop_and_wait()?;
        systemctl(&["enable", UNIT])?;
        systemctl(&["restart", UNIT])
    }

    pub fn disable() -> Result<bool> {
        let path = unit_path()?;
        if !path.exists() {
            return Ok(false);
        }
        // Let a running sync finish instead of letting systemd kill it.
        background::stop_and_wait()?;
        systemctl(&["disable", "--now", UNIT])?;
        fs::remove_file(&path).with_context(|| format!("could not remove {}", path.display()))?;
        systemctl(&["daemon-reload"])?;
        Ok(true)
    }
}

#[cfg(any(windows, test))]
fn task_xml(user: &str, executable: &str) -> String {
    let escape = |value: &str| {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    // Naming the user in the trigger lets a standard account register the task.
    // The battery and time limits default to stopping long-running tasks.
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Author"><Exec><Command>{executable}</Command><Arguments>start-background</Arguments></Exec></Actions>
</Task>
"#,
        user = escape(user),
        executable = escape(executable)
    )
}

#[cfg(windows)]
mod platform {
    use std::{env, io::Write};

    use super::*;

    const TASK: &str = "AgentSync";

    pub fn enable() -> Result<()> {
        require_saved_connection()?;
        let user = format!(
            "{}\\{}",
            env::var("USERDOMAIN").context("USERDOMAIN is not set")?,
            env::var("USERNAME").context("USERNAME is not set")?
        );
        let executable = env::current_exe()?;
        let xml = task_xml(&user, &executable.display().to_string());
        let mut file = tempfile::Builder::new().suffix(".xml").tempfile()?;
        let encoded: Vec<u8> = std::iter::once(0xFEFF)
            .chain(xml.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        file.write_all(&encoded)?;
        // Close the handle so schtasks can open the file.
        let path = file.into_temp_path();
        run(Command::new("schtasks")
            .args(["/Create", "/F", "/TN", TASK, "/XML"])
            .arg(&path))?;
        background::start(None)
    }

    pub fn disable() -> Result<bool> {
        let exists = Command::new("schtasks")
            .args(["/Query", "/TN", TASK])
            .output()
            .context("could not run schtasks")?
            .status
            .success();
        if exists {
            background::stop()?;
            run(Command::new("schtasks").args(["/Delete", "/F", "/TN", TASK]))?;
        }
        Ok(exists)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    use super::*;

    const UNSUPPORTED: &str =
        "autostart supports Linux and Windows; run `agentsync background` from a service manager";

    pub fn enable() -> Result<()> {
        anyhow::bail!(UNSUPPORTED)
    }

    pub fn disable() -> Result<bool> {
        anyhow::bail!(UNSUPPORTED)
    }
}

/// Start the worker now and at every login.
pub fn enable() -> Result<()> {
    platform::enable()
}

/// Undo `enable` and stop the worker. Returns false when it was not enabled.
pub fn disable() -> Result<bool> {
    platform::disable()
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn the_unit_escapes_paths_and_restarts_only_after_failures() {
        let unit = super::platform::unit(
            "/home/me/my $tools/100%/agentsync",
            &[("CLAUDE_CONFIG_DIR", "/home/me/a \"b\"".into())],
        );
        assert!(
            unit.contains("ExecStart=\"/home/me/my $$tools/100%%/agentsync\" background\n"),
            "{unit}"
        );
        assert!(
            unit.contains("Environment=\"CLAUDE_CONFIG_DIR=/home/me/a \\\"b\\\"\"\n"),
            "{unit}"
        );
        // `stop-background` exits cleanly and must stay stopped.
        assert!(unit.contains("Restart=on-failure\n"), "{unit}");
        assert!(unit.contains("WantedBy=default.target\n"), "{unit}");
    }

    #[test]
    fn the_task_runs_at_logon_for_one_user_even_on_battery() {
        let xml = super::task_xml(r"WORK\a&b", r"C:\Program Files\agentsync.exe");
        assert!(
            xml.contains(r"<LogonTrigger><Enabled>true</Enabled><UserId>WORK\a&amp;b</UserId>")
        );
        assert!(xml.contains(r"<Command>C:\Program Files\agentsync.exe</Command>"));
        assert!(xml.contains("<Arguments>start-background</Arguments>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
    }
}
