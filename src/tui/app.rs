mod tree;
mod view;

use std::{
    collections::{BTreeSet, HashSet},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::Result;
use crossterm::event::{
    self, Event, KeyCode as K, KeyEvent, KeyEventKind, KeyModifiers as M, MouseButton,
    MouseEventKind,
};
use ratatui::{prelude::*, widgets::*};
use ratatui_textarea::TextArea;

use super::{clipboard::TextClipboard, output::Output, widgets as ui};
use crate::{
    agent::MissingPlugin,
    config::Config,
    db::FileVersion,
    model::{ResourceKind, Scope, Visibility},
    service::{
        self, DocumentSetView, PullRequest, PushRequest, RemoteSkillView, SkillView, VersionsOf,
    },
};

/// Each tab has a pane with local items and one with archived items.
const TABS: [&str; 5] = ["Skills", "Instructions", "Memory", "Config", "History"];
const PANES: usize = TABS.len() * 2;
/// First pane of the History tab, which has no file reader.
const HISTORY: usize = PANES - 2;

/// The kind of files a tab lists as sets of documents.
fn document_kind(pane: usize) -> Option<ResourceKind> {
    match pane / 2 {
        1 => Some(ResourceKind::Instructions),
        2 => Some(ResourceKind::Memory),
        3 => Some(ResourceKind::Config),
        _ => None,
    }
}

#[derive(Clone)]
enum Item {
    Local(SkillView),
    Remote(RemoteSkillView),
    /// Local files when `author_email` is `None`, else archived ones.
    Documents(DocumentSetView),
    Project(service::HistoryProject),
}
impl Item {
    fn label(&self) -> String {
        match self {
            Self::Local(s) => format!("{} [{}]", s.name, s.scope),
            Self::Remote(s) => format!(
                "{} [{}] {} ({}, v{})",
                s.name, s.scope, s.author_email, s.visibility, s.sync_version
            ),
            Self::Documents(set) => match &set.author_email {
                None => format!("{} [{}]", set.name, set.scope),
                Some(author) => format!(
                    "{} [{}] {author} ({}, v{})",
                    set.name, set.scope, set.visibility, set.sync_version
                ),
            },
            Self::Project(p) => format!(
                "{} {} [{}] {}{}",
                p.sessions,
                if p.sessions == 1 {
                    "session"
                } else {
                    "sessions"
                },
                if p.excluded {
                    "never syncs"
                } else {
                    p.visibility.as_str()
                },
                p.name,
                p.shared_by
                    .as_ref()
                    .map(|author| format!(" ({author})"))
                    .unwrap_or_default()
            ),
        }
    }
    fn document(&self) -> String {
        match self {
            Self::Local(s) => format!(
                "{} [{}]\n{}\n{} files\n\nEnter or Right: expand skill\nSelect a file to read it.\nF6: push the whole skill",
                s.name,
                s.scope,
                s.project_key,
                s.files.len()
            ),
            Self::Remote(s) => format!(
                "{} [{}]\nAuthor: {} | {} | v{}\n{} files\n\nEnter or Right: expand skill\nSelect a file to read it.\nF7: pull the whole skill\nDelete: remove it from the archive (author only)",
                s.name,
                s.scope,
                s.author_email,
                s.visibility,
                s.sync_version,
                s.files.len()
            ),
            Self::Documents(set) => {
                let location = match (&set.author_email, set.scope) {
                    (Some(author), _) => format!("Author: {author} | v{}", set.sync_version),
                    (None, Scope::Global) if set.kind == ResourceKind::Config => {
                        "Files in the Claude configuration directory.\nOnly portable settings are listed and synced.".into()
                    }
                    (None, Scope::Global) => {
                        "CLAUDE.md in the Claude configuration directory".into()
                    }
                    (None, Scope::Project) => set.project_path.clone().unwrap_or_default(),
                };
                let actions = if set.author_email.is_some() {
                    "F7: pull these files into this device\nF4: old copies\nDelete: remove them from the archive (author only)"
                } else {
                    "F6: push these files\nF4: old copies"
                };
                format!(
                    "{} [{}]\n{location}\n{} {}\n\nEnter or Right: expand\nSelect a file to read it.\n{actions}{}",
                    set.name,
                    set.scope,
                    set.files.len(),
                    if set.files.len() == 1 {
                        "file"
                    } else {
                        "files"
                    },
                    plugin_hint(&set.missing_plugins)
                )
            }
            Self::Project(_) => self.label(),
        }
    }
}
/// How to install the plugins that are enabled but missing on this device.
fn plugin_hint(missing: &[MissingPlugin]) -> String {
    if missing.is_empty() {
        return String::new();
    }
    let mut text = "\n\nEnabled, but not installed on this device:".to_owned();
    for plugin in missing {
        text.push_str(&format!("\nclaude plugin install {}", plugin.id));
    }
    let unknown: BTreeSet<_> = missing
        .iter()
        .filter_map(|plugin| plugin.unknown_marketplace.as_deref())
        .collect();
    if !unknown.is_empty() {
        let names = Vec::from_iter(unknown).join(", ");
        text.push_str(&format!("\n\nAdd these marketplaces first: {names}"));
    }
    text
}

/// The saved URL is ignored while an environment override is set.
fn override_note() -> &'static str {
    if std::env::var("AGENTSYNC_DATABASE_URL").is_ok_and(|url| !url.trim().is_empty()) {
        " AGENTSYNC_DATABASE_URL still overrides it on the next launch."
    } else {
        ""
    }
}

#[derive(Clone)]
enum Action {
    Refresh,
    SyncAll,
    Push(PushRequest),
    Pull(PullRequest),
    Visibility(service::HistoryProject, Visibility),
    Exclude(service::HistoryProject, bool),
    /// List the older copies of the named files.
    Versions(String, VersionsOf),
    Restore(FileVersion),
    RemoveSkill(RemoteSkillView),
    RemoveDocuments(DocumentSetView),
    RemoveProject(service::HistoryProject),
}
enum Update {
    Done(String, Option<PullRequest>),
    Versions(String, Vec<FileVersion>),
    Connected(Config, Option<String>),
    Disconnected(Option<String>),
}
enum Dialog {
    Connection,
    /// Ask for a CA certificate after TLS trust fails for this connection.
    Certificate(Config),
    Filter,
    Overwrite(PullRequest),
    /// Confirm removing a skill or project from the archive.
    Remove(Action),
    /// Choose an older copy to restore.
    Versions(String, Vec<FileVersion>, ListState),
    Help,
}

#[derive(Default)]
struct Geometry {
    tabs: Vec<Rect>,
    buttons: Vec<Rect>,
    browser: Rect,
    browsers: [Rect; PANES],
    output: Rect,
    field: Rect,
    apply: Rect,
    cancel: Rect,
}

#[derive(Default)]
struct Browser {
    items: Vec<Item>,
    selection: ListState,
    expanded: HashSet<String>,
    filter: String,
}

type Refresh = mpsc::Receiver<Result<Vec<Item>>>;

impl Browser {
    fn rows(&self) -> Vec<tree::Row> {
        tree::rows(&self.items, &self.expanded, &self.filter)
    }
    fn replace(&mut self, items: Vec<Item>) {
        let selected = self
            .selection
            .selected()
            .and_then(|i| self.rows().get(i).map(|r| r.key.clone()));
        self.items = items;
        let rows = self.rows();
        let index = selected
            .and_then(|key| rows.iter().position(|r| r.key == key))
            .unwrap_or(0);
        self.selection.select((!rows.is_empty()).then_some(index));
    }
}
pub struct App {
    browsers: [Browser; PANES],
    refreshes: [Option<Refresh>; PANES],
    cancellation: Option<crate::operation::Cancellation>,
    config: Option<Config>,
    tab: usize,
    output: Output,
    focus_output: bool,
    status: String,
    /// When the archive last synced and the next sync is due.
    schedule: String,
    schedule_read: Option<Instant>,
    busy: bool,
    receiver: Option<mpsc::Receiver<Result<Update>>>,
    dialog: Option<Dialog>,
    dialog_focus: usize,
    input: TextArea<'static>,
    pending: Option<Action>,
    /// The connection being saved, kept so a TLS failure can retry it with a CA.
    attempt: Option<Config>,
    geometry: Geometry,
    clipboard: TextClipboard,
    dragging: bool,
    quit_requested: bool,
    too_small: bool,
}
impl App {
    fn empty(config: Option<Config>) -> Self {
        Self {
            config,
            tab: 0,
            browsers: Default::default(),
            refreshes: Default::default(),
            cancellation: None,
            output: Output::default(),
            focus_output: false,
            status: "Loading local skills...".into(),
            schedule: String::new(),
            schedule_read: None,
            busy: false,
            receiver: None,
            dialog: None,
            dialog_focus: 0,
            input: ui::text(""),
            pending: None,
            attempt: None,
            geometry: Geometry::default(),
            clipboard: TextClipboard::new("AGENTSYNC_CLIPBOARD"),
            dragging: false,
            quit_requested: false,
            too_small: false,
        }
    }
    pub fn new(config: Option<Config>) -> Self {
        let mut app = Self::empty(config);
        app.action(Action::Refresh);
        if let Some(config) = app.config.clone()
            && let Some(path) = config.missing_certificate()
        {
            let reason = format!("Saved TLS CA certificate {} is missing.", path.display());
            app.certificate_dialog(config, &reason);
        }
        app
    }
    fn spawn(&mut self, task: impl FnOnce() -> Result<Update> + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(task());
        });
        self.receiver = Some(rx);
        self.busy = true;
        self.status = "Working...".into();
    }
    fn focus_browser(&mut self, index: usize) {
        if self.tab != index {
            self.tab = index;
            self.preview();
        }
        self.focus_output = false;
    }
    fn refresh(&mut self) {
        for pane in (self.tab & !1)..=(self.tab | 1) {
            if self.refreshes[pane].is_some() || (pane % 2 == 1 && self.config.is_none()) {
                continue;
            }
            let config = self.config.clone();
            let (tx, rx) = mpsc::channel();
            self.refreshes[pane] = Some(rx);
            thread::spawn(move || {
                let result = match pane {
                    0 => service::list_skills()
                        .map(|items| items.into_iter().map(Item::Local).collect()),
                    1 => service::list_remote_skills(config.as_ref().unwrap())
                        .map(|items| items.into_iter().map(Item::Remote).collect()),
                    HISTORY => service::local_projects()
                        .map(|v| v.into_iter().map(Item::Project).collect()),
                    pane => match (document_kind(pane), pane % 2) {
                        (Some(kind), 0) => service::list_documents(kind)
                            .map(|items| items.into_iter().map(Item::Documents).collect()),
                        (Some(kind), _) => {
                            service::list_remote_documents(config.as_ref().unwrap(), kind)
                                .map(|items| items.into_iter().map(Item::Documents).collect())
                        }
                        (None, _) => service::remote_projects(config.as_ref().unwrap())
                            .map(|v| v.into_iter().map(Item::Project).collect()),
                    },
                };
                let _ = tx.send(result);
            });
        }
    }
    fn poll_refresh(&mut self) -> bool {
        let mut changed = false;
        for pane in 0..PANES {
            let Some(rx) = &self.refreshes[pane] else {
                continue;
            };
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => continue,
                Err(_) => Err(anyhow::anyhow!("Refresh worker stopped")),
            };
            self.refreshes[pane] = None;
            changed = true;
            match result {
                Ok(items) => {
                    self.browsers[pane].replace(items);
                    if pane == self.tab {
                        self.preview();
                        if self.status.starts_with("Loading") {
                            self.status.clear();
                        }
                    }
                }
                Err(error) => {
                    self.status = format!("Error: {error:#}");
                    if crate::db::certificate_required(&error)
                        && self.dialog.is_none()
                        && !self.busy
                        && let Some(config) = self.config.clone()
                    {
                        self.certificate_dialog(config, &format!("{error:#}."));
                    }
                }
            }
        }
        if changed {
            let (local, remote) = self.browsers.split_at_mut(HISTORY + 1);
            let settings: std::collections::HashMap<_, _> = remote[0]
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::Project(p) if p.shared_by.is_none() => {
                        Some((&p.key, (p.visibility, p.excluded)))
                    }
                    _ => None,
                })
                .collect();
            for item in &mut local[HISTORY].items {
                if let Item::Project(p) = item {
                    (p.visibility, p.excluded) = settings.get(&p.key).copied().unwrap_or_default();
                }
            }
        }
        changed
    }
    /// Reread the schedule now and then, because the background worker updates it.
    fn poll_schedule(&mut self) -> bool {
        if self
            .schedule_read
            .is_some_and(|read| read.elapsed() < Duration::from_secs(5))
        {
            return false;
        }
        self.schedule_read = Some(Instant::now());
        let text = self.config.as_ref().map_or_else(String::new, |config| {
            crate::schedule::load(&config.database_url).describe(
                SystemTime::now(),
                crate::background::running().unwrap_or(false),
            )
        });
        let changed = text != self.schedule;
        self.schedule = text;
        changed
    }
    fn start_sync(&mut self, task: impl FnOnce() -> Result<Update> + Send + 'static) {
        let token = crate::operation::Cancellation::default();
        self.cancellation = Some(token.clone());
        self.spawn(move || token.run(task));
    }
    fn cancel(&mut self) {
        if self.cancellation.as_ref().is_some_and(|c| c.cancel()) {
            self.status = "Cancelling sync…".into();
        }
    }
    fn action(&mut self, action: Action) {
        if matches!(action, Action::Refresh)
            && (self.tab.is_multiple_of(2) || self.config.is_some())
        {
            self.refresh();
            return;
        }
        if self.busy {
            return;
        }
        let needs_connection = matches!(
            action,
            Action::SyncAll
                | Action::Push(..)
                | Action::Pull(..)
                | Action::Visibility(..)
                | Action::Exclude(..)
                | Action::Versions(..)
                | Action::Restore(..)
                | Action::RemoveSkill(..)
                | Action::RemoveDocuments(..)
                | Action::RemoveProject(..)
        ) || (matches!(action, Action::Refresh) && self.tab % 2 == 1);
        if needs_connection && self.config.is_none() {
            self.connection_dialog("");
            self.pending = Some(action);
            self.status = "Enter a SQL connection URL to sync.".into();
            return;
        }
        let config = self.config.clone();
        if let Action::Visibility(project, visibility) = action {
            self.spawn(move || {
                service::set_project_visibility(config.as_ref().unwrap(), &project, visibility)?;
                Ok(Update::Done(
                    format!("{} is {visibility}", project.name),
                    None,
                ))
            });
            return;
        }
        if let Action::Versions(name, wanted) = action {
            self.spawn(move || {
                let versions = service::list_versions(config.as_ref().unwrap(), &wanted)?;
                Ok(if versions.is_empty() {
                    Update::Done(format!("No old copies of {name} are kept."), None)
                } else {
                    Update::Versions(name, versions)
                })
            });
            return;
        }
        self.start_sync(move || {
            let connected = || config.as_ref().ok_or_else(|| anyhow::anyhow!("Connect to a database first"));
            match action {
                Action::Refresh | Action::Visibility(..) | Action::Versions(..) => unreachable!(),
                Action::Exclude(project, excluded) => {
                    service::set_project_excluded(connected()?, &project, excluded)?;
                    let name = project.name;
                    Ok(Update::Done(if excluded {
                        format!("{name} no longer syncs on any device. Archived data stays until you delete it.")
                    } else {
                        format!("{name} syncs again.")
                    }, None))
                }
                Action::Restore(version) => {
                    let result = service::restore_version(connected()?, &version)?;
                    Ok(Update::Done(format!("Restored {}. {}", version.file.path, super::summary(&result)), None))
                }
                Action::RemoveSkill(skill) => {
                    let files = service::remove_remote_skill(connected()?, &skill)?;
                    Ok(Update::Done(format!("Removed skill {} from the archive ({files} files). Local copies are kept.", skill.name), None))
                }
                Action::RemoveDocuments(set) => {
                    let files = service::remove_remote_documents(connected()?, &set)?;
                    Ok(Update::Done(format!("Removed the {} of {} from the archive ({files} files). Local files are kept.", set.kind, set.name), None))
                }
                Action::RemoveProject(project) => {
                    let sessions = service::remove_remote_project(connected()?, &project)?;
                    Ok(Update::Done(format!("Removed project {} and {sessions} sessions from the archive. Local transcripts are kept.", project.name), None))
                }
                Action::SyncAll => Ok(Update::Done(super::summary(&service::sync_all(connected()?)?), None)),
                Action::Push(request) => Ok(Update::Done(super::summary(&service::push(connected()?,request)?),None)),
                Action::Pull(mut request) => {
                    if request.scope==Scope::Project && request.project_root.is_none() {
                        request.project_root=Some(service::list_projects()?.into_iter().find(|p|Some(&p.key)==request.project_key.as_ref())
                            .ok_or_else(||anyhow::anyhow!("Open the checkout for this project before pulling into it"))?.path);
                    }
                    let result = service::pull(connected()?, request.clone())?;
                    let confirmation = (result.conflicts > 0).then_some(request);
                    Ok(Update::Done(super::summary(&result), confirmation))
                }
            }
        });
    }
    fn connection_dialog(&mut self, url: &str) {
        self.input = ui::text(url);
        self.input.move_cursor(ratatui_textarea::CursorMove::End);
        self.input.set_mask_char('•');
        self.dialog_focus = 0;
        self.pending = None;
        self.dialog = Some(Dialog::Connection);
    }
    /// Open the connection dialog with the active URL so it can be replaced or cleared.
    fn configure(&mut self) {
        if self.busy {
            self.status = "Wait for the current operation before changing the database.".into();
            return;
        }
        let url = self
            .config
            .as_ref()
            .map(|config| config.database_url.clone())
            .unwrap_or_default();
        self.connection_dialog(&url);
        self.status = if self.config.is_some() {
            "Edit the URL and press Enter. Clear it to disconnect.".into()
        } else {
            "Enter a SQL connection URL to sync.".into()
        };
    }
    /// Prompt for a PEM CA file, keeping any pending action for after the retry.
    fn certificate_dialog(&mut self, config: Config, reason: &str) {
        let suggested = config
            .tls_ca_cert
            .clone()
            .or_else(|| std::env::var_os("AGENTSYNC_TLS_CA_CERT").map(Into::into))
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        self.input = ui::text(&suggested);
        self.input.move_cursor(ratatui_textarea::CursorMove::End);
        self.dialog_focus = 0;
        self.dialog = Some(Dialog::Certificate(config));
        self.status = format!("Error: {reason} Enter the CA certificate path.");
    }
    fn connect(&mut self, config: Config, dialog: Dialog) {
        self.attempt = Some(config.clone());
        self.dialog = Some(dialog);
        self.spawn(move || {
            let config = config.connect_and_save()?;
            let mut background_error = None;
            if !cfg!(test) && crate::background::enabled() {
                background_error = crate::background::start(None)
                    .err()
                    .map(|error| error.to_string());
            }
            Ok(Update::Connected(config, background_error))
        });
    }
    fn reset_remote(&mut self) {
        for pane in (1..PANES).step_by(2) {
            self.browsers[pane] = Browser::default();
            self.refreshes[pane] = None;
        }
        self.refresh();
        self.preview();
    }
    fn visible(&self) -> Vec<tree::Row> {
        self.browsers[self.tab].rows()
    }
    fn selected_row(&self) -> Option<tree::Row> {
        self.browsers[self.tab]
            .selection
            .selected()
            .and_then(|i| self.visible().get(i).cloned())
    }
    fn selected(&self) -> Option<&Item> {
        self.selected_row()
            .map(|row| &self.browsers[self.tab].items[row.item])
    }
    fn preview(&mut self) {
        let text = self.selected_row().map_or_else(
            || match self.tab {
                4 => "No memory yet.\nSessions save notes about a project while they work; they appear here.\nF3 refreshes.".into(),
                5 => "No archived memory. F5 syncs local files; F3 refreshes.".into(),
                2 => "No instruction files found.\nGlobal: ~/.claude/CLAUDE.md.\nProjects: CLAUDE.md, CLAUDE.local.md and AGENTS.md files that Git does not track.\nF3 refreshes.".into(),
                3 => "No archived instruction files. F5 syncs local ones; F3 refreshes.".into(),
                _ => "No items. F3 refreshes; / filters by name, author or file path.".into(),
            },
            |row| match row.node {
                tree::Node::File(index) => self.browsers[self.tab].items[row.item].files().unwrap()
                    [index]
                    .content
                    .clone(),
                tree::Node::Directory(path) => {
                    format!("{path}\n\nEnter or Right: expand directory\nSelect a file to read it.")
                }
                tree::Node::Item => self.browsers[self.tab].items[row.item].document(),
            },
        );
        if !self.output.matches_body(&text) {
            self.output.set(&text, "");
        }
    }
    fn toggle_branch(&mut self) -> bool {
        if let Some(row) = self.selected_row().filter(|row| row.branch) {
            if !self.browsers[self.tab].expanded.remove(&row.key) {
                self.browsers[self.tab].expanded.insert(row.key);
            }
            self.preview();
            return true;
        }
        false
    }
    fn tree_arrow(&mut self, right: bool) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if right {
            if row.branch {
                if !row.open {
                    self.toggle_branch();
                } else if self
                    .visible()
                    .get(self.browsers[self.tab].selection.selected().unwrap_or(0) + 1)
                    .is_some_and(|child| child.parent.as_deref() == Some(&row.key))
                {
                    self.select(self.browsers[self.tab].selection.selected().unwrap_or(0) + 1);
                }
            }
        } else if row.branch && row.open && self.browsers[self.tab].filter.is_empty() {
            self.toggle_branch();
        } else if let Some(parent) = row.parent
            && let Some(index) = self.visible().iter().position(|row| row.key == parent)
        {
            self.select(index);
        }
    }
    fn select(&mut self, index: usize) {
        let len = self.visible().len();
        self.browsers[self.tab]
            .selection
            .select((len > 0).then_some(index.min(len.saturating_sub(1))));
        self.preview();
    }
    fn poll(&mut self) -> bool {
        // Unit tests must not read the developer's own sync status.
        let rescheduled = !cfg!(test) && self.poll_schedule();
        let refreshed = self.poll_refresh() || rescheduled;
        let result = self.receiver.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("background task stopped unexpectedly")))
            }
            Err(mpsc::TryRecvError::Empty) => None,
        });
        if let Some(result) = result {
            self.receiver = None;
            self.schedule_read = None;
            let was_sync = self.cancellation.take().is_some();
            self.busy = false;
            match result {
                Ok(Update::Done(status, confirmation)) => {
                    self.status = status;
                    self.refreshes = Default::default();
                    self.refresh();
                    if let Some(request) = confirmation {
                        self.dialog_focus = 1;
                        self.dialog = Some(Dialog::Overwrite(request));
                    }
                }
                Ok(Update::Versions(name, versions)) => {
                    self.status = "The current copy is kept when you restore an old one.".into();
                    self.dialog_focus = 1;
                    let first = ListState::default().with_selected(Some(0));
                    self.dialog = Some(Dialog::Versions(name, versions, first));
                }
                Ok(Update::Connected(config, background_error)) => {
                    self.attempt = None;
                    let switched = self.config.as_ref().map(|old| old.database_url.as_str())
                        != Some(config.database_url.as_str());
                    let target = crate::config::redact_database_url(&config.database_url);
                    self.config = Some(config);
                    self.dialog = None;
                    self.status = background_error.map_or_else(
                        || {
                            format!(
                                "Connected to {target}. URL saved privately in config.toml.{}",
                                override_note()
                            )
                        },
                        |error| {
                            format!(
                                "Error: connected, but background sync could not start: {error}"
                            )
                        },
                    );
                    if switched {
                        self.reset_remote();
                    }
                    if let Some(action) = self.pending.take() {
                        self.action(action);
                    }
                }
                Ok(Update::Disconnected(warning)) => {
                    self.config = None;
                    self.dialog = None;
                    self.pending = None;
                    self.status = warning.map_or_else(
                        || format!("Disconnected. Saved URL removed.{}", override_note()),
                        |error| {
                            format!(
                                "Error: disconnected, but background sync did not stop: {error}"
                            )
                        },
                    );
                    self.reset_remote();
                }
                Err(error) => {
                    let attempt = self.attempt.take();
                    self.status = format!("Error: {error:#}");
                    if crate::db::certificate_required(&error)
                        && let Some(config) = attempt.or_else(|| self.config.clone())
                    {
                        self.certificate_dialog(config, &format!("{error:#}."));
                    } else if was_sync {
                        self.refreshes = Default::default();
                        self.refresh();
                    }
                }
            }
            return true;
        }
        refreshed
    }
    fn switch(&mut self, tab: usize) {
        self.focus_browser(tab);
        self.action(Action::Refresh);
    }
    fn activate(&mut self) {
        if self.tab < HISTORY && !self.toggle_branch() {
            self.focus_output = true;
        }
    }
    fn main_sync(&mut self) {
        self.action(Action::SyncAll);
    }
    fn toolbar(&mut self, i: usize) {
        match i {
            0 => self.main_sync(),
            1 => {
                let request = match self.selected() {
                    Some(Item::Local(s)) => PushRequest {
                        scope: s.scope,
                        project_root: s.project_path.clone(),
                        project_key: Some(s.project_key.clone()),
                        resource: "skills".into(),
                        skill_name: Some(s.name.clone()),
                    },
                    Some(Item::Documents(set)) if set.author_email.is_none() => PushRequest {
                        scope: set.scope,
                        project_root: set.project_path.clone(),
                        project_key: Some(set.project_key.clone()),
                        resource: set.kind.to_string(),
                        skill_name: None,
                    },
                    _ => return,
                };
                self.action(Action::Push(request));
            }
            2 => {
                let request = match self.selected() {
                    Some(Item::Remote(s)) => PullRequest {
                        scope: s.scope,
                        project_root: None,
                        project_key: Some(s.project_key.clone()),
                        resource: "skills".into(),
                        author: Some(s.author_email.clone()),
                        skill_name: Some(s.name.clone()),
                        overwrite: false,
                    },
                    Some(Item::Documents(set)) if set.author_email.is_some() => PullRequest {
                        scope: set.scope,
                        project_root: None,
                        project_key: Some(set.project_key.clone()),
                        resource: set.kind.to_string(),
                        author: set.author_email.clone(),
                        skill_name: None,
                        overwrite: false,
                    },
                    _ => return,
                };
                self.action(Action::Pull(request));
            }
            3 => self.configure(),
            4 => {
                self.dialog_focus = 1;
                self.dialog = Some(Dialog::Help);
            }
            5 => self.quit_requested = self.quit(),
            6 => self.cancel(),
            _ => {}
        }
    }
    /// Show the older copies of the selected file, set of files or project.
    fn request_versions(&mut self) {
        let email = self.config.as_ref().map(|config| config.email.as_str());
        let mine = |author: &str| email.is_none_or(|email| email.is_empty() || email == author);
        let row = self.selected_row();
        let wanted = match (row, self.selected()) {
            (Some(row), Some(Item::Documents(set)))
                if set.author_email.as_deref().is_none_or(mine) =>
            {
                let file = match row.node {
                    tree::Node::File(index) => Some(&set.files[index].path),
                    _ => None,
                };
                Some((
                    file.unwrap_or(&set.name).clone(),
                    VersionsOf::Documents {
                        kind: set.kind,
                        scope: set.scope,
                        project_key: set.project_key.clone(),
                        path: file.cloned(),
                    },
                ))
            }
            (_, Some(Item::Project(project))) if project.shared_by.is_none() => Some((
                format!("sessions of {}", project.name),
                VersionsOf::Sessions {
                    project_key: project.key.clone(),
                },
            )),
            _ => None,
        };
        match wanted {
            Some((name, wanted)) => self.action(Action::Versions(name, wanted)),
            None => {
                self.status =
                    "Select your own instructions, memory or project to see old copies.".into();
            }
        }
    }
    /// Ask before removing the selected remote skill or project.
    fn request_remove(&mut self) {
        let email = self.config.as_ref().map(|config| config.email.as_str());
        let action = match (self.tab, self.selected()) {
            (1, Some(Item::Remote(skill))) => {
                if email.is_some_and(|email| !email.is_empty() && email != skill.author_email) {
                    self.status = "Only the author can remove this skill.".into();
                    return;
                }
                Action::RemoveSkill(skill.clone())
            }
            (pane, Some(Item::Documents(set))) if pane % 2 == 1 => {
                if email.is_some_and(|email| {
                    !email.is_empty() && set.author_email.as_deref() != Some(email)
                }) {
                    self.status = "Only the author can remove these files.".into();
                    return;
                }
                Action::RemoveDocuments(set.clone())
            }
            (pane, Some(Item::Project(project))) if pane % 2 == 1 => {
                if project.shared_by.is_some() {
                    self.status = "Only the project owner can remove its sessions.".into();
                    return;
                }
                Action::RemoveProject(project.clone())
            }
            _ => {
                self.status = "Select a remote skill, set of files or project to remove.".into();
                return;
            }
        };
        self.dialog_focus = 1;
        self.dialog = Some(Dialog::Remove(action));
    }
    fn dialog_available(&self) -> bool {
        !self.busy || matches!(self.dialog, Some(Dialog::Filter | Dialog::Help))
    }
    fn submit(&mut self) {
        if !self.dialog_available() {
            return;
        }
        match self.dialog.take() {
            Some(Dialog::Connection) => {
                let url = ui::value(&self.input).trim().to_owned();
                if url.is_empty() && self.config.is_some() {
                    self.dialog = Some(Dialog::Connection);
                    self.spawn(move || {
                        crate::config::forget()?;
                        let warning = if cfg!(test) {
                            None
                        } else {
                            crate::background::stop()
                                .err()
                                .map(|error| error.to_string())
                        };
                        Ok(Update::Disconnected(warning))
                    });
                    return;
                }
                let mut config = Config::from_url(url);
                if let Err(error) = config.validate() {
                    self.status = format!("Error: {error}");
                    self.dialog = Some(Dialog::Connection);
                    return;
                }
                // Keep a previously trusted CA; a stale path leads to the certificate prompt.
                config.tls_ca_cert = self.config.as_ref().and_then(|old| old.tls_ca_cert.clone());
                self.connect(config, Dialog::Connection);
            }
            Some(Dialog::Certificate(mut config)) => {
                let path = ui::value(&self.input).trim().to_owned();
                if path.is_empty() {
                    self.status =
                        "Error: a CA certificate path is required for this server.".into();
                    self.dialog = Some(Dialog::Certificate(config));
                    return;
                }
                config.tls_ca_cert = Some(path.into());
                self.connect(config.clone(), Dialog::Certificate(config));
            }
            Some(Dialog::Filter) => {
                self.browsers[self.tab].filter = ui::value(&self.input);
                self.select(0);
            }
            Some(Dialog::Overwrite(mut request)) => {
                request.overwrite = true;
                self.action(Action::Pull(request));
            }
            Some(Dialog::Remove(action)) => self.action(action),
            Some(Dialog::Versions(_, mut versions, selection)) => {
                if let Some(index) = selection.selected().filter(|index| *index < versions.len()) {
                    self.action(Action::Restore(versions.swap_remove(index)));
                }
            }
            _ => {}
        }
    }
    fn quit(&mut self) -> bool {
        if self.busy {
            self.status = "Operation running. Press Esc to cancel, then Ctrl+Q to quit.".into();
        }
        !self.busy
    }
    fn key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if key.modifiers.contains(M::CONTROL) && key.code == K::Char('q') {
            return self.quit();
        }
        if self.too_small {
            return false;
        }
        if self.dialog.is_some() {
            match key.code {
                K::Esc if self.dialog_available() => {
                    self.dialog = None;
                    self.pending = None;
                }
                K::Tab | K::BackTab => {
                    let first = usize::from(!matches!(
                        self.dialog,
                        Some(Dialog::Connection | Dialog::Certificate(_) | Dialog::Filter)
                    ));
                    self.dialog_focus = if key.code == K::BackTab {
                        if self.dialog_focus <= first {
                            2
                        } else {
                            self.dialog_focus - 1
                        }
                    } else if self.dialog_focus >= 2 {
                        first
                    } else {
                        self.dialog_focus + 1
                    };
                }
                K::Enter if self.dialog_focus == 2 && self.dialog_available() => {
                    self.dialog = None;
                    self.pending = None;
                }
                K::Enter => self.submit(),
                K::Up | K::Down => {
                    if let Some(Dialog::Versions(_, versions, selection)) = &mut self.dialog {
                        let current = selection.selected().unwrap_or(0);
                        let next = if key.code == K::Up {
                            current.saturating_sub(1)
                        } else {
                            (current + 1).min(versions.len() - 1)
                        };
                        selection.select(Some(next));
                    } else if self.dialog_focus == 0 && self.dialog_available() {
                        self.edit_input(key);
                    }
                }
                K::Char('r')
                    if key.modifiers.contains(M::CONTROL)
                        && matches!(self.dialog, Some(Dialog::Connection)) =>
                {
                    if self.input.mask_char().is_some() {
                        self.input.clear_mask_char();
                    } else {
                        self.input.set_mask_char('•');
                    }
                }
                _ if matches!(
                    self.dialog,
                    Some(Dialog::Connection | Dialog::Certificate(_) | Dialog::Filter)
                ) && self.dialog_available()
                    && self.dialog_focus == 0 =>
                {
                    self.edit_input(key)
                }
                _ => {}
            }
            return false;
        }
        if key.modifiers.contains(M::ALT) {
            if let K::Char(digit @ '1'..='9') = key.code {
                let tab = digit as usize - '1' as usize;
                if tab < TABS.len() {
                    self.switch(tab * 2);
                }
            }
            return false;
        }
        if key.modifiers.contains(M::CONTROL) {
            match key.code {
                K::Char('c') => {
                    let text = if self.focus_output {
                        self.output.copy(0)
                    } else {
                        self.selected_row().map_or(String::new(), |row| row.label)
                    };
                    self.clipboard.copy(text);
                    return false;
                }
                K::Char('s') => {
                    self.action(Action::SyncAll);
                    return false;
                }
                _ => {}
            }
        }
        match key.code {
            K::Tab | K::BackTab => {
                let backward = key.code == K::BackTab;
                let local = self.tab & !1;
                if self.tab >= HISTORY {
                    self.focus_browser(self.tab ^ 1);
                } else if self.focus_output {
                    self.focus_browser(local + usize::from(backward));
                } else if (self.tab % 2 == 1) != backward {
                    self.focus_output = true;
                } else {
                    self.focus_browser(self.tab ^ 1);
                }
            }
            K::F(1) => {
                self.dialog_focus = 1;
                self.dialog = Some(Dialog::Help);
            }
            K::F(2) => self.configure(),
            K::F(3) => self.action(Action::Refresh),
            K::F(4) if !self.busy => self.request_versions(),
            K::F(5) => self.main_sync(),
            K::F(6) => self.toolbar(1),
            K::F(7) => self.toolbar(2),
            K::Delete if !self.busy => self.request_remove(),
            K::F(8) => {
                if let Some(Item::Project(p)) = self.selected() {
                    if p.shared_by.is_some() {
                        self.status = "Only the project owner can change visibility.".into();
                    } else {
                        let visibility = if p.visibility == Visibility::Private {
                            Visibility::Public
                        } else {
                            Visibility::Private
                        };
                        self.action(Action::Visibility(p.clone(), visibility));
                    }
                }
            }
            K::F(9) => {
                if let Some(Item::Project(p)) = self.selected() {
                    if p.shared_by.is_some() {
                        self.status = "Only your own projects can be excluded from sync.".into();
                    } else {
                        self.action(Action::Exclude(p.clone(), !p.excluded));
                    }
                }
            }
            K::Char('/') => {
                self.dialog_focus = 0;
                self.input = ui::text(&self.browsers[self.tab].filter);
                self.dialog = Some(Dialog::Filter);
            }
            K::Esc if self.cancellation.is_some() => self.cancel(),
            K::Esc => self.focus_output = false,
            _ if self.focus_output => self.output.key(0, key),
            K::Left => self.tree_arrow(false),
            K::Right => self.tree_arrow(true),
            K::Up => self.select(
                self.browsers[self.tab]
                    .selection
                    .selected()
                    .unwrap_or(0)
                    .saturating_sub(1),
            ),
            K::Down => self.select(
                self.browsers[self.tab]
                    .selection
                    .selected()
                    .map_or(0, |i| i + 1),
            ),
            K::Enter
                if self.tab % 2 == 1
                    && self.config.is_none()
                    && self.browsers[self.tab].items.is_empty() =>
            {
                self.action(Action::Refresh)
            }
            K::Enter => self.activate(),
            _ => {}
        }
        false
    }
    fn edit_input(&mut self, key: KeyEvent) {
        if key.modifiers.contains(M::CONTROL) {
            match key.code {
                K::Char('c') => {
                    self.clipboard.copy(ui::copied(&self.input));
                    return;
                }
                K::Char('v') => {
                    match self.clipboard.paste() {
                        Ok(text) => {
                            self.input.insert_str(text.replace(['\r', '\n'], ""));
                        }
                        Err(e) => self.status = e.to_string(),
                    }
                    return;
                }
                _ => {}
            }
        }
        if key.code == K::Char('m') && key.modifiers.contains(M::CONTROL) {
            return;
        }
        if !matches!(
            key.code,
            K::Enter | K::Tab | K::BackTab | K::Char('\n' | '\r')
        ) {
            ui::edit(&mut self.input, key);
        }
    }
    fn mouse(&mut self, event: event::MouseEvent) {
        let point = Position::new(event.column, event.row);
        if self.dialog.is_some() {
            if event.kind == MouseEventKind::Down(MouseButton::Left) {
                if self.geometry.apply.contains(point) {
                    self.submit();
                } else if self.geometry.cancel.contains(point) && self.dialog_available() {
                    self.dialog = None;
                    self.pending = None;
                } else if self.geometry.field.contains(point) && self.dialog_available() {
                    self.dialog_focus = 0;
                    self.input.cancel_selection();
                    ui::click(&mut self.input, self.geometry.field, point);
                    self.input.start_selection();
                    self.dragging = true;
                }
            } else if event.kind == MouseEventKind::Drag(MouseButton::Left) && self.dragging {
                ui::click(&mut self.input, self.geometry.field, point);
            } else if event.kind == MouseEventKind::Up(MouseButton::Left) {
                self.dragging = false;
            }
            return;
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.dragging = false;
                if let Some(pane) = self
                    .geometry
                    .browsers
                    .iter()
                    .position(|r| r.contains(point))
                {
                    self.focus_browser(pane);
                    self.geometry.browser = self.geometry.browsers[pane];
                    if pane % 2 == 1 && self.config.is_none() {
                        self.action(Action::Refresh);
                        return;
                    }
                }
                if let Some(i) = self.geometry.tabs.iter().position(|r| r.contains(point)) {
                    self.switch(i * 2);
                } else if let Some(i) = self.geometry.buttons.iter().position(|r| r.contains(point))
                {
                    self.toolbar(i);
                } else if self
                    .geometry
                    .browser
                    .inner(Margin::new(1, 1))
                    .contains(point)
                {
                    self.focus_output = false;
                    let index = self.browsers[self.tab].selection.offset()
                        + usize::from(point.y - self.geometry.browser.y - 1);
                    if index < self.visible().len() {
                        let same = self.browsers[self.tab].selection.selected() == Some(index);
                        self.select(index);
                        if same || self.selected_row().is_some_and(|row| row.branch) {
                            self.activate();
                        }
                    }
                } else if self.output.click(0, self.geometry.output, point, true) {
                    self.focus_output = true;
                    self.dragging = true;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                self.output.click(0, self.geometry.output, point, false);
            }
            MouseEventKind::Up(MouseButton::Left) => self.dragging = false,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if event.kind == MouseEventKind::ScrollUp {
                    -3
                } else {
                    3
                };
                if self.geometry.output.contains(point) {
                    if event.modifiers.contains(M::SHIFT) {
                        self.output.scroll(0, 0, delta);
                    } else {
                        self.output.scroll(0, delta, 0);
                    }
                } else if let Some(pane) = self
                    .geometry
                    .browsers
                    .iter()
                    .position(|r| r.contains(point))
                {
                    self.focus_browser(pane);
                    self.select(
                        self.browsers[self.tab]
                            .selection
                            .selected()
                            .unwrap_or(0)
                            .saturating_add_signed(delta as isize),
                    );
                }
            }
            _ => {}
        }
    }
    pub fn run(&mut self, terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
        let mut dirty = true;
        loop {
            if self.poll() || dirty {
                terminal.draw(|frame| self.draw(frame))?;
            }
            dirty = false;
            if !event::poll(Duration::from_millis(50))? {
                continue;
            }
            dirty = true;
            match event::read()? {
                Event::Key(key) if self.key(key) => break,
                Event::Paste(text)
                    if !self.too_small
                        && self.dialog_available()
                        && matches!(
                            self.dialog,
                            Some(Dialog::Connection | Dialog::Certificate(_) | Dialog::Filter)
                        )
                        && self.dialog_focus == 0 =>
                {
                    self.input.insert_str(text.replace(['\r', '\n'], ""));
                }
                Event::Mouse(mouse) => {
                    self.mouse(mouse);
                    if self.quit_requested {
                        break;
                    }
                }
                Event::Resize(..) => {
                    self.geometry = Geometry::default();
                    self.dragging = false;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    pub(super) fn render_for_tree(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        if let Ok(directory) = std::env::var("AGENTSYNC_LAYOUT_DIR") {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                format!(
                    "{directory}/{width}x{height}-{}.txt",
                    if app.dialog.is_some() {
                        "dialog"
                    } else {
                        "main"
                    }
                ),
                &text,
            )
            .unwrap();
        }
        text
    }
    #[test]
    fn layouts_show_complete_controls_and_clear_hit_targets_on_resize() {
        let mut app = App::empty(None);
        for (width, height) in [(72, 26), (80, 26), (100, 30), (120, 40), (160, 48)] {
            let text = render_for_tree(&mut app, width, height);
            for label in [
                "Local skills",
                "Remote skills",
                "F5 Sync",
                "F6 Push",
                "F7 Pull",
                "F1 Help",
                "F2 Database",
                "Alt+1 Skills",
                "Alt+2 Instructions",
                "Alt+3 Memory",
                "Alt+4 Config",
                "Alt+5 History",
                "^Q Quit",
            ] {
                assert!(
                    text.contains(label),
                    "missing {label} at {width}x{height}\n{text}"
                );
            }
            for rect in &app.geometry.buttons {
                assert_eq!(rect.bottom(), height);
                assert_eq!(rect.height, 3);
                assert!(rect.right() <= width);
            }
            for pair in app.geometry.buttons.windows(2) {
                assert!(pair[0].right() <= pair[1].x);
            }
            app.dialog = Some(Dialog::Connection);
            let text = render_for_tree(&mut app, width, height);
            for label in [
                "SQL connection URL",
                "Connect",
                "Esc Cancel",
                "Postgres, SQLite, MySQL/MariaDB, libSQL/Turso.",
            ] {
                assert!(text.contains(label), "{label}\n{text}");
            }
            assert!(app.geometry.apply.bottom() < height);
            app.dialog = None;
        }
        assert!(render_for_tree(&mut app, 55, 18).contains("Ctrl+Q quits"));
        assert!(app.geometry.buttons.is_empty());
        assert_eq!(app.geometry.output, Rect::default());
        app.key(KeyEvent::new(K::F(5), M::NONE));
        assert!(app.dialog.is_none(), "hidden controls cannot start a sync");
    }
    #[test]
    fn the_schedule_yields_to_a_long_status() {
        let mut app = App::empty(None);
        app.schedule = "Synced 2h ago, next in 4h".into();
        app.status = "Done".into();
        let text = render_for_tree(&mut app, 72, 26);
        let line = text.lines().nth(22).unwrap();
        assert!(line.starts_with("Done"), "{text}");
        assert!(line.ends_with("Synced 2h ago, next in 4h"), "{text}");
        app.status = "x".repeat(60);
        let text = render_for_tree(&mut app, 72, 26);
        assert!(!text.contains("Synced 2h ago"), "{text}");
    }
    #[test]
    fn workbench_reader_and_dialog_use_the_terminal_background() {
        let mut app = App::empty(None);
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        for dialog in [
            None,
            Some(Dialog::Connection),
            Some(Dialog::Filter),
            Some(Dialog::Help),
        ] {
            app.dialog = dialog;
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(89, 0)].bg, Color::Reset);
            assert_eq!(
                buffer[(app.geometry.output.x + 2, app.geometry.output.y + 2)].bg,
                Color::Reset
            );
            let field = app.geometry.field;
            if !field.is_empty() {
                assert_eq!(buffer[(field.x + 2, field.y + 1)].bg, Color::Reset);
            }
        }
    }

    #[test]
    fn focus_cycles_dialog_cancellation_and_blank_clicks_are_safe() {
        let mut app = App::empty(None);
        app.key(KeyEvent::new(K::Tab, M::NONE));
        assert_eq!(app.tab, 1);
        app.key(KeyEvent::new(K::Tab, M::NONE));
        assert!(app.focus_output);
        app.key(KeyEvent::new(K::BackTab, M::SHIFT));
        assert!(!app.focus_output);
        app.dialog = Some(Dialog::Filter);
        app.input = ui::text("original");
        app.key(KeyEvent::new(K::Tab, M::NONE));
        assert_eq!(app.dialog_focus, 1);
        app.key(KeyEvent::new(K::BackTab, M::SHIFT));
        assert_eq!(app.dialog_focus, 0);
        app.key(KeyEvent::new(K::BackTab, M::SHIFT));
        assert_eq!(app.dialog_focus, 2);
        app.key(KeyEvent::new(K::Enter, M::NONE));
        assert!(app.dialog.is_none());
        assert!(app.browsers[app.tab].filter.is_empty());
        render_for_tree(&mut app, 72, 26);
        app.mouse(event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 12,
            row: 0,
            modifiers: M::NONE,
        });
        assert!(!app.busy);
        assert!(app.dialog.is_none());
        app.key(KeyEvent::new(K::F(5), M::NONE));
        assert!(matches!(app.dialog, Some(Dialog::Connection)));
        app.key(KeyEvent::new(K::Esc, M::NONE));
        assert!(app.pending.is_none());
    }
    #[test]
    fn config_dialog_edits_the_active_url_and_can_reveal_it() {
        let mut app = App::empty(Some(Config::from_url(
            "postgres://alice:secret@localhost/agentsync".into(),
        )));
        app.key(KeyEvent::new(K::F(2), M::NONE));
        assert!(matches!(app.dialog, Some(Dialog::Connection)));
        assert_eq!(
            ui::value(&app.input),
            "postgres://alice:secret@localhost/agentsync"
        );
        assert!(app.input.mask_char().is_some());
        let text = super::tests::render_for_tree(&mut app, 100, 30);
        assert!(
            text.contains("Current: postgres://alice:***@localhost/agentsync"),
            "{text}"
        );
        assert!(text.contains("Save"), "{text}");
        assert!(!text.contains("secret"), "{text}");
        app.key(KeyEvent::new(K::Char('r'), M::CONTROL));
        assert!(app.input.mask_char().is_none());
        assert!(render_for_tree(&mut app, 100, 30).contains("alice:secret"));
        app.key(KeyEvent::new(K::Esc, M::NONE));
        assert!(app.dialog.is_none());

        // The toolbar button opens the same dialog; a running operation blocks it.
        render_for_tree(&mut app, 100, 30);
        let button = app.geometry.buttons[3];
        app.mouse(event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: button.x + 1,
            row: button.y + 1,
            modifiers: M::NONE,
        });
        assert!(matches!(app.dialog, Some(Dialog::Connection)));
        app.dialog = None;
        app.busy = true;
        app.key(KeyEvent::new(K::F(2), M::NONE));
        assert!(app.dialog.is_none());
    }

    #[test]
    fn untrusted_tls_prompts_for_a_ca_path_and_keeps_the_pending_sync() {
        let mut app = App::empty(None);
        app.key(KeyEvent::new(K::F(5), M::NONE));
        app.input = ui::text("postgres://db.example/agentsync");
        app.attempt = Some(Config::from_url("postgres://db.example/agentsync".into()));
        let (sender, receiver) = mpsc::channel();
        app.receiver = Some(receiver);
        app.busy = true;
        sender
            .send(Err(anyhow::anyhow!(
                "invalid peer certificate: UnknownIssuer"
            )
            .context(crate::db::CertificateRequired)))
            .unwrap();
        app.poll();
        assert!(matches!(app.dialog, Some(Dialog::Certificate(_))));
        assert!(matches!(app.pending, Some(Action::SyncAll)));
        let text = super::tests::render_for_tree(&mut app, 100, 30);
        assert!(text.contains("TLS CA certificate required"), "{text}");
        assert!(text.contains("db.example"), "{text}");

        // An empty path is rejected without leaving the prompt.
        app.submit();
        assert!(matches!(app.dialog, Some(Dialog::Certificate(_))));
        assert!(app.status.contains("CA certificate path is required"));

        // A typed path is attached to the retried connection.
        for character in "/agentsync-missing/ca.pem".chars() {
            app.key(KeyEvent::new(K::Char(character), M::NONE));
        }
        app.submit();
        assert!(app.busy);
        assert_eq!(
            app.attempt.as_ref().unwrap().tls_ca_cert.as_deref(),
            Some(std::path::Path::new("/agentsync-missing/ca.pem"))
        );
        let retried = app.receiver.take().unwrap().recv().unwrap();
        assert!(retried.is_err_and(|error| crate::db::certificate_required(&error)));
    }

    #[test]
    fn a_missing_saved_ca_file_is_requested_at_startup() {
        let mut config = Config::from_url("sqlite:///agentsync-test-missing/archive.db".into());
        config.tls_ca_cert = Some("/agentsync-missing/ca.pem".into());
        let app = App::new(Some(config));
        assert!(matches!(app.dialog, Some(Dialog::Certificate(_))));
        assert_eq!(ui::value(&app.input), "/agentsync-missing/ca.pem");
        assert!(app.status.contains("is missing"));
    }

    #[test]
    fn switching_databases_clears_cached_remote_results() {
        let mut app = App::empty(Some(Config::from_url(
            "sqlite:///agentsync-test-missing/old.db".into(),
        )));
        app.browsers[HISTORY + 1].items = vec![Item::Project(service::HistoryProject {
            key: "k".into(),
            name: "old".into(),
            sessions: 1,
            visibility: Visibility::Private,
            shared_by: None,
            excluded: false,
        })];
        let (sender, receiver) = mpsc::channel();
        app.receiver = Some(receiver);
        app.busy = true;
        sender
            .send(Ok(Update::Connected(
                Config::from_url("sqlite:///agentsync-test-missing/new.db".into()),
                None,
            )))
            .unwrap();
        app.poll();
        assert!(app.browsers[HISTORY + 1].items.is_empty());
        assert_eq!(
            app.config.as_ref().unwrap().database_url,
            "sqlite:///agentsync-test-missing/new.db"
        );
        let (sender, receiver) = mpsc::channel();
        app.receiver = Some(receiver);
        sender.send(Ok(Update::Disconnected(None))).unwrap();
        app.poll();
        assert!(app.config.is_none());
        assert!(app.status.starts_with("Disconnected"));
    }

    #[test]
    fn filters_have_explicit_clipboard_undo_redo_and_readonly_output() {
        let mut app = App::empty(None);
        app.dialog = Some(Dialog::Filter);
        app.clipboard.copy("hello 世界\nsecond".into());
        app.edit_input(KeyEvent::new(K::Char('v'), M::CONTROL));
        assert_eq!(ui::value(&app.input), "hello 世界second");
        app.edit_input(KeyEvent::new(K::Char('z'), M::CONTROL));
        assert_eq!(ui::value(&app.input), "");
        app.edit_input(KeyEvent::new(K::Char('y'), M::CONTROL));
        assert_eq!(ui::value(&app.input), "hello 世界second");
        app.edit_input(KeyEvent::new(K::Char('a'), M::CONTROL));
        app.edit_input(KeyEvent::new(K::Char('c'), M::CONTROL));
        assert_eq!(app.clipboard.paste().unwrap(), "hello 世界second");
        app.dialog = None;
        app.focus_output = true;
        app.output.set("immutable", "");
        app.key(KeyEvent::new(K::Char('v'), M::CONTROL));
        app.key(KeyEvent::new(K::Char('z'), M::CONTROL));
        assert_eq!(app.output.copy(0), "immutable");
    }
}

#[cfg(test)]
mod tree_tests {
    use super::*;

    fn skill() -> SkillView {
        SkillView {
            id: "global:test".into(),
            name: "test".into(),
            scope: Scope::Global,
            project_key: "".into(),
            project_path: None,
            files: vec![
                service::SkillFileView {
                    path: "skills/test/SKILL.md".into(),
                    title: "SKILL.md".into(),
                    content: "skill document".into(),
                },
                service::SkillFileView {
                    path: "skills/test/scripts/run.rs".into(),
                    title: "scripts/run.rs".into(),
                    content: "helper document 世界".into(),
                },
            ],
        }
    }
    #[test]
    fn remote_refresh_preserves_interactive_cached_selection() {
        let s = skill();
        let remote = RemoteSkillView {
            id: "remote".into(),
            name: s.name,
            scope: s.scope,
            project_key: s.project_key,
            author_email: "user@example.com".into(),
            visibility: Visibility::Private,
            sync_version: 1,
            files: s.files,
        };
        let mut app = App::empty(None);
        app.focus_browser(1);
        app.browsers[1].replace(vec![Item::Remote(remote.clone())]);
        let (sender, receiver) = mpsc::channel();
        app.refreshes[1] = Some(receiver);
        app.key(KeyEvent::new(K::Right, M::NONE));
        app.select(2);
        assert_eq!(app.output.copy(0), "skill document");
        let mut newer = remote;
        newer.files[0].content = "refreshed content".into();
        sender.send(Ok(vec![Item::Remote(newer)])).unwrap();
        app.poll();
        assert_eq!(app.output.copy(0), "refreshed content");
        assert_eq!(app.browsers[1].selection.selected(), Some(2));
    }
    #[test]
    fn delete_asks_before_removing_owned_remote_items_only() {
        let project = |shared_by: Option<&str>| service::HistoryProject {
            key: "key".into(),
            name: "app".into(),
            sessions: 2,
            visibility: Visibility::Private,
            shared_by: shared_by.map(Into::into),
            excluded: false,
        };
        let mut app = App::empty(None);
        app.focus_browser(HISTORY + 1);
        app.browsers[HISTORY + 1].replace(vec![Item::Project(project(Some("other@example.com")))]);
        app.key(KeyEvent::new(K::Delete, M::NONE));
        assert!(app.dialog.is_none());
        assert!(app.status.contains("Only the project owner"));

        app.browsers[HISTORY + 1].replace(vec![Item::Project(project(None))]);
        app.key(KeyEvent::new(K::Delete, M::NONE));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Remove(Action::RemoveProject(ref p))) if p.key == "key"
        ));
        let text = super::tests::render_for_tree(&mut app, 100, 30);
        assert!(text.contains("Remove project app and its 2 sessions"));
        app.key(KeyEvent::new(K::Esc, M::NONE));
        assert!(app.dialog.is_none());

        // Local items are never removed from the archive.
        app.focus_browser(HISTORY);
        app.browsers[HISTORY].replace(vec![Item::Project(project(None))]);
        app.key(KeyEvent::new(K::Delete, M::NONE));
        assert!(app.dialog.is_none());
    }
    fn instructions(author: Option<&str>) -> DocumentSetView {
        DocumentSetView {
            kind: ResourceKind::Instructions,
            id: format!("{author:?}:project:app"),
            name: "app".into(),
            scope: Scope::Project,
            project_key: "git-app".into(),
            project_path: Some("/work/app".into()),
            author_email: author.map(Into::into),
            visibility: Visibility::Private,
            sync_version: 2,
            files: vec![
                service::SkillFileView {
                    path: "AGENTS.md".into(),
                    title: "AGENTS.md".into(),
                    content: "root rules".into(),
                },
                service::SkillFileView {
                    path: "docs/AGENTS.md".into(),
                    title: "docs/AGENTS.md".into(),
                    content: "docs rules".into(),
                },
            ],
            missing_plugins: Vec::new(),
        }
    }
    #[test]
    fn config_tab_shows_how_to_install_missing_plugins() {
        let mut app = App::empty(None);
        app.key(KeyEvent::new(K::Char('4'), M::ALT));
        assert_eq!(document_kind(app.tab), Some(ResourceKind::Config));
        let missing = |id: &str, marketplace: Option<&str>| MissingPlugin {
            id: id.into(),
            unknown_marketplace: marketplace.map(Into::into),
        };
        let settings = DocumentSetView {
            kind: ResourceKind::Config,
            scope: Scope::Global,
            missing_plugins: vec![missing("a@official", None), missing("b@team", Some("team"))],
            ..instructions(None)
        };
        app.browsers[6].replace(vec![Item::Documents(settings)]);
        app.select(0);
        let text = super::tests::render_for_tree(&mut app, 100, 30);
        for label in [
            "Local config",
            "Remote config",
            "Only portable settings are listed",
            "claude plugin install a@official",
            "claude plugin install b@team",
            "Add these marketplaces first: team",
        ] {
            assert!(text.contains(label), "{label}\n{text}");
        }
    }

    #[test]
    fn old_copies_are_listed_previewed_and_restored() {
        let mut app = App::empty(Some(Config::from_url("sqlite:///unused.db".into())));
        app.focus_browser(4);
        let memory = DocumentSetView {
            kind: ResourceKind::Memory,
            ..instructions(None)
        };
        app.browsers[4].replace(vec![Item::Documents(memory)]);
        let version = |path: &str, text: &str| FileVersion {
            id: path.into(),
            file: crate::db::FileId {
                kind: ResourceKind::Memory,
                scope: Scope::Project,
                project_key: "key".into(),
                path: path.into(),
            },
            size: 2048,
            saved_at: SystemTime::now() - Duration::from_secs(3 * 3600),
            preview: text.into(),
        };
        let (sender, receiver) = mpsc::channel();
        app.receiver = Some(receiver);
        app.busy = true;
        let versions = vec![
            version("memory/new.md", "newest text"),
            version("memory/old.md", "oldest text"),
        ];
        let update = Update::Versions("app".into(), versions);
        sender.send(Ok(update)).unwrap();
        assert!(app.poll());
        for (width, height) in [(72, 26), (120, 40)] {
            let text = super::tests::render_for_tree(&mut app, width, height);
            for label in [
                "Old copies of app",
                "3h ago    2.0 KB  new.md",
                "newest text",
                "Restore",
            ] {
                assert!(text.contains(label), "{label}\n{text}");
            }
        }
        for _ in 0..3 {
            app.key(KeyEvent::new(K::Down, M::NONE));
        }
        let text = super::tests::render_for_tree(&mut app, 72, 26);
        assert!(text.contains("oldest text"), "{text}");
        app.key(KeyEvent::new(K::Esc, M::NONE));
        assert!(app.dialog.is_none() && !app.busy);
    }

    #[test]
    fn only_own_projects_can_be_excluded() {
        let mut app = App::empty(None);
        app.focus_browser(HISTORY + 1);
        let project = |excluded, shared_by: Option<&str>| {
            Item::Project(service::HistoryProject {
                key: "key".into(),
                name: "app".into(),
                sessions: 1,
                visibility: Visibility::Private,
                shared_by: shared_by.map(Into::into),
                excluded,
            })
        };
        assert_eq!(project(true, None).label(), "1 session [never syncs] app");
        app.browsers[HISTORY + 1].replace(vec![project(false, Some("other@example.com"))]);
        app.key(KeyEvent::new(K::F(9), M::NONE));
        assert!(app.status.contains("Only your own projects"));
        app.browsers[HISTORY + 1].replace(vec![project(true, None)]);
        app.key(KeyEvent::new(K::F(9), M::NONE));
        assert!(matches!(app.pending, Some(Action::Exclude(_, false))));
    }

    #[test]
    fn instructions_tab_sits_between_skills_and_history() {
        let mut app = App::empty(None);
        app.key(KeyEvent::new(K::Char('2'), M::ALT));
        assert_eq!(app.tab, 2);
        let text = super::tests::render_for_tree(&mut app, 72, 26);
        for label in [
            "Local instructions",
            "Remote instructions",
            "No instruction files",
        ] {
            assert!(text.contains(label), "{label}\n{text}");
        }
        app.key(KeyEvent::new(K::Char('5'), M::ALT));
        assert_eq!(app.tab, HISTORY);
        let text = super::tests::render_for_tree(&mut app, 72, 26);
        assert!(text.contains("Local projects"), "{text}");
        // Tab labels are hit targets for the same tabs.
        let agents = app.geometry.tabs[1];
        app.mouse(event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: agents.x + 2,
            row: agents.y,
            modifiers: M::NONE,
        });
        assert_eq!(app.tab, 2);
        app.key(KeyEvent::new(K::Char('1'), M::ALT));
        assert_eq!(app.tab, 0);
    }
    #[test]
    fn instruction_files_open_in_the_reader_and_push_pull_or_remove_their_scope() {
        let mut app = App::empty(None);
        app.switch(2);
        app.browsers[2].replace(vec![Item::Documents(instructions(None))]);
        app.select(0);
        assert!(app.output.copy(0).contains("F6: push these files"));
        app.key(KeyEvent::new(K::Right, M::NONE));
        app.key(KeyEvent::new(K::Down, M::NONE));
        app.key(KeyEvent::new(K::Down, M::NONE));
        assert_eq!(app.output.copy(0), "root rules");
        let text = super::tests::render_for_tree(&mut app, 100, 30);
        assert!(text.contains("File: AGENTS.md"), "{text}");

        // Without a database the push waits behind the connection dialog.
        app.key(KeyEvent::new(K::F(6), M::NONE));
        assert!(matches!(
            app.pending,
            Some(Action::Push(ref request)) if request.resource == "instructions"
                && request.project_root.as_deref() == Some("/work/app")
                && request.skill_name.is_none()
        ));
        app.key(KeyEvent::new(K::Esc, M::NONE));

        // Tab cycles local -> remote -> reader within the tab.
        app.key(KeyEvent::new(K::Tab, M::NONE));
        assert_eq!(app.tab, 3);
        app.key(KeyEvent::new(K::Tab, M::NONE));
        assert!(app.focus_output);
        app.key(KeyEvent::new(K::Tab, M::NONE));
        assert_eq!((app.tab, app.focus_output), (2, false));
        app.key(KeyEvent::new(K::BackTab, M::SHIFT));
        assert_eq!((app.tab, app.focus_output), (2, true));
        app.key(KeyEvent::new(K::BackTab, M::SHIFT));
        assert_eq!((app.tab, app.focus_output), (3, false));

        app.browsers[3].replace(vec![Item::Documents(instructions(Some("me@example.com")))]);
        app.select(0);
        app.key(KeyEvent::new(K::F(7), M::NONE));
        assert!(matches!(
            app.pending,
            Some(Action::Pull(ref request)) if request.resource == "instructions"
                && request.author.as_deref() == Some("me@example.com")
        ));
        app.key(KeyEvent::new(K::Esc, M::NONE));
        // F6 on an archived set does nothing.
        app.key(KeyEvent::new(K::F(6), M::NONE));
        assert!(app.dialog.is_none());

        app.config = Some(Config {
            email: "other@example.com".into(),
            ..Config::from_url("sqlite:///agentsync-test-missing/a.db".into())
        });
        app.key(KeyEvent::new(K::Delete, M::NONE));
        assert!(app.dialog.is_none());
        assert!(app.status.contains("Only the author"));
        app.config.as_mut().unwrap().email = "me@example.com".into();
        app.key(KeyEvent::new(K::Delete, M::NONE));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Remove(Action::RemoveDocuments(_)))
        ));
        let text = super::tests::render_for_tree(&mut app, 100, 30);
        assert!(text.contains("Remove the instructions of app"), "{text}");
    }
    #[test]
    fn skill_tree_opens_individual_files_and_navigates_parents() {
        let mut app = App::empty(None);
        app.browsers[app.tab].items = vec![Item::Local(skill())];
        app.select(0);
        assert_eq!(app.visible().len(), 1);
        assert!(!app.output.copy(0).contains("skill document"));
        app.key(KeyEvent::new(K::Right, M::NONE));
        assert_eq!(app.visible().len(), 3); // skill, scripts/, SKILL.md
        app.key(KeyEvent::new(K::Down, M::NONE));
        app.key(KeyEvent::new(K::Enter, M::NONE));
        assert_eq!(app.visible().len(), 4);
        app.key(KeyEvent::new(K::Down, M::NONE));
        assert_eq!(app.output.copy(0), "helper document 世界");
        assert!(matches!(app.selected(),Some(Item::Local(s)) if s.name == "test"));
        app.key(KeyEvent::new(K::Left, M::NONE));
        assert!(matches!(
            app.selected_row().unwrap().node,
            tree::Node::Directory(_)
        ));
        app.key(KeyEvent::new(K::Left, M::NONE));
        assert_eq!(app.visible().len(), 3);
        app.key(KeyEvent::new(K::Left, M::NONE));
        assert_eq!(app.browsers[app.tab].selection.selected(), Some(0));
        app.key(KeyEvent::new(K::Left, M::NONE));
        assert_eq!(app.visible().len(), 1);
        app.key(KeyEvent::new(K::Enter, M::NONE));
        app.select(2);
        assert_eq!(app.output.copy(0), "skill document");
        let rendered = super::tests::render_for_tree(&mut app, 72, 26);
        assert!(rendered.contains("File: SKILL.md"));
        assert!(!rendered.contains("Browse | /"));
    }
    #[test]
    fn remote_file_filter_preserves_ancestors_and_sync_owner() {
        let mut app = App::empty(None);
        let s = skill();
        app.browsers[app.tab].items = vec![Item::Remote(RemoteSkillView {
            id: "author:test".into(),
            name: s.name,
            scope: s.scope,
            project_key: s.project_key,
            author_email: "author@example.com".into(),
            visibility: Visibility::Public,
            sync_version: 7,
            files: s.files,
        })];
        app.browsers[app.tab].filter = "run.rs".into();
        app.select(0);
        let rows = app.visible();
        assert_eq!(rows.len(), 3);
        assert!(rows[0].label.contains("author@example.com"));
        assert!(rows[1].label.contains("scripts/"));
        app.select(2);
        assert_eq!(app.output.copy(0), "helper document 世界");
        assert!(
            matches!(app.selected(),Some(Item::Remote(s)) if s.author_email == "author@example.com")
        );
        app.browsers[app.tab].filter.clear();
        app.select(0);
        assert_eq!(app.visible().len(), 1);
        // A mouse click on the folder expands it even when another row was selected.
        super::tests::render_for_tree(&mut app, 72, 26);
        app.mouse(event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 2,
            modifiers: M::NONE,
        });
        assert_eq!(app.visible().len(), 3);
    }
}
