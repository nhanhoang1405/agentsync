use std::io::{IsTerminal, Write};

use agentsync::{autostart, background, config::Config, service, tui};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    version,
    about = "Browse and synchronize Claude Code skills, instructions and histories"
)]
struct Args {
    /// SQL connection URL (or use the saved connection)
    #[arg(long, global = true)]
    database_url: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Sync owned global resources and discovered local projects; newer files win
    SyncAll,
    /// Run scheduled sync in the foreground for a service manager
    Background,
    /// Start the detached worker, which syncs every 6 hours
    StartBackground,
    /// Request the worker to stop after its current operation
    StopBackground,
    /// Start the worker now and at every login (Linux and Windows)
    EnableAutostart,
    /// Stop the worker and no longer start it at login
    DisableAutostart,
    /// Permanently delete archived data left from Codex support
    RemoveCodexData {
        /// Delete without asking
        #[arg(long)]
        yes: bool,
    },
}

const NO_CONNECTION: &str = "a SQL connection URL is required: use --database-url or AGENTSYNC_DATABASE_URL, or connect once in the TUI";

fn remove_codex_data(config: &Config, confirmed: bool) -> Result<()> {
    let data = service::codex_data(config)?;
    if data.files.is_empty() {
        println!("The archive holds no Codex data.");
        return Ok(());
    }
    println!("Your archive holds these files from Codex:");
    for (kind, count) in &data.files {
        println!("  {kind}: {count}");
    }
    println!("  total size: {:.1} MiB", data.bytes as f64 / 1_048_576.0);
    if !confirmed {
        if !std::io::stdin().is_terminal() {
            bail!("run this in a terminal to confirm, or pass --yes");
        }
        print!("This cannot be undone. Type yes to delete them: ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != "yes" {
            println!("Nothing was deleted.");
            return Ok(());
        }
    }
    println!("Deleted {} files.", service::remove_codex_data(config)?);
    Ok(())
}

fn run() -> Result<()> {
    let args = Args::parse();
    let config = || match &args.database_url {
        Some(url) => Ok(Some(
            Config::from_url(url.clone()).with_environment_certificate(),
        )),
        None => Config::load_optional(),
    };
    match args.command {
        Some(Command::SyncAll) => {
            let config = config()?.context(NO_CONNECTION)?;
            let result = service::sync_all(&config)?;
            println!("{}", tui::summary(&result));
            Ok(())
        }
        Some(Command::Background) => background::run(args.database_url.as_deref()),
        Some(Command::StartBackground) => {
            config()?
                .context("configure a database before starting background sync")?
                .validate()?;
            background::start(args.database_url.as_deref())
        }
        Some(Command::StopBackground) => {
            println!(
                "{}",
                if background::stop()? {
                    "Background sync will stop."
                } else {
                    "Background sync is already stopped."
                }
            );
            Ok(())
        }
        Some(Command::EnableAutostart) => {
            autostart::enable()?;
            println!("Background sync is running and starts at login.");
            Ok(())
        }
        Some(Command::DisableAutostart) => {
            println!(
                "{}",
                if autostart::disable()? {
                    "Background sync stopped and no longer starts at login."
                } else {
                    "Autostart is not enabled."
                }
            );
            Ok(())
        }
        Some(Command::RemoveCodexData { yes }) => {
            remove_codex_data(&config()?.context(NO_CONNECTION)?, yes)
        }
        None => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                bail!(
                    "the TUI requires a terminal; use agentsync sync-all for noninteractive sync"
                );
            }
            let config = config()?;
            if config.is_some() && background::enabled() {
                background::start(args.database_url.as_deref())?;
            }
            tui::run(config)
        }
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("agentsync: {error:#}");
        std::process::exit(1);
    }
}
