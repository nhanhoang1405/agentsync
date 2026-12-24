use super::*;

impl App {
    pub(super) fn draw(&mut self, frame: &mut Frame) {
        self.geometry = Geometry::default();
        self.too_small = frame.area().width < 72 || frame.area().height < 26;
        if self.too_small {
            frame.render_widget(
                Paragraph::new(
                    "AgentSync needs 72 x 26 cells.\nResize the terminal. Ctrl+Q quits.",
                ),
                frame.area(),
            );
            return;
        }
        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .split(frame.area());
        let labels = [" Alt+1 Skills", " Alt+2 Instructions", " Alt+3 History"];
        let mut widths = labels
            .iter()
            .map(|label| Constraint::Length(label.len() as u16 + 3))
            .collect::<Vec<_>>();
        widths.push(Constraint::Min(0));
        let tabs = Layout::horizontal(widths).split(rows[0]);
        for (i, label) in labels.iter().enumerate() {
            frame.render_widget(
                Paragraph::new(*label).style(if self.tab / 2 == i {
                    ui::selected()
                } else {
                    Style::default()
                }),
                tabs[i],
            );
            self.geometry.tabs.push(tabs[i]);
        }
        let panels = Layout::horizontal([
            Constraint::Percentage(if self.tab < HISTORY { 40 } else { 50 }),
            Constraint::Min(1),
        ])
        .split(rows[1]);
        let local = self.tab & !1;
        if self.tab < HISTORY {
            let boxes =
                Layout::vertical([Constraint::Percentage(50), Constraint::Min(1)]).split(panels[0]);
            self.geometry.browsers[local] = boxes[0];
            self.geometry.browsers[local + 1] = boxes[1];
            self.geometry.output = panels[1];
        } else {
            self.geometry.browsers[local] = panels[0];
            self.geometry.browsers[local + 1] = panels[1];
        }
        self.geometry.browser = self.geometry.browsers[self.tab];
        for pane in (self.tab & !1)..=(self.tab | 1) {
            let active = pane == self.tab;
            let browser = &mut self.browsers[pane];
            let (items, expanded, filter, state) = (
                &browser.items,
                &browser.expanded,
                &browser.filter,
                &mut browser.selection,
            );
            let mut title = [
                "Local skills",
                "Remote skills",
                "Local instructions",
                "Remote instructions",
                "Local projects",
                "Remote projects",
            ][pane]
                .to_string();
            if !filter.is_empty() {
                title = format!("Filter: {filter}");
            }
            if self.refreshes[pane].is_some() {
                title.push_str(" · refreshing");
            }
            if pane % 2 == 1 && self.config.is_none() {
                title.push_str(" · connect");
            }
            let labels = tree::rows(items, expanded, filter)
                .into_iter()
                .map(|r| ListItem::new(r.label));
            frame.render_stateful_widget(
                List::new(labels)
                    .block(ui::panel(title, active && !self.focus_output))
                    .highlight_style(if active {
                        ui::selected()
                    } else {
                        Style::default()
                    }),
                self.geometry.browsers[pane],
                state,
            );
        }
        if self.tab < HISTORY {
            let reader_title = self
                .selected_row()
                .and_then(|row| match row.node {
                    tree::Node::File(index) => Some(
                        self.browsers[self.tab].items[row.item].files().unwrap()[index]
                            .title
                            .clone(),
                    ),
                    _ => None,
                })
                .map_or_else(|| "Plain text".into(), |file| format!("File: {file}"));
            self.output.draw(
                frame,
                0,
                panels[1],
                &reader_title,
                self.focus_output && self.dialog.is_none(),
            );
        }
        // The result of the last action comes first; the schedule fills what is left.
        let room = rows[2].width as usize;
        let schedule = Line::from(self.schedule.as_str());
        if schedule.width() + 2 + Line::from(self.status.as_str()).width() <= room {
            frame.render_widget(
                Paragraph::new(schedule.style(ui::MUTED)).alignment(Alignment::Right),
                rows[2],
            );
        }
        frame.render_widget(Paragraph::new(self.status.as_str()), rows[2]);
        let mut labels = vec![
            "F5 Sync",
            "F6 Push",
            "F7 Pull",
            "F2 Config",
            "F1 Help",
            "^Q Quit",
        ];
        if self.cancellation.is_some() {
            labels.push("Esc Cancel");
        }
        let mut widths = vec![Constraint::Min(0)];
        widths.extend(
            labels
                .iter()
                .map(|label| Constraint::Length(label.len() as u16 + 2)),
        );
        let toolbar = Layout::horizontal(widths).split(rows[3]);
        let count = toolbar[0].inner(Margin::new(0, 1));
        let items = self.visible().len();
        frame.render_widget(
            Paragraph::new(format!(
                "{} {}",
                items,
                if items == 1 { "item" } else { "items" }
            )),
            count,
        );
        for (i, label) in labels.iter().enumerate() {
            ui::button(frame, label, toolbar[i + 1], false);
            self.geometry.buttons.push(toolbar[i + 1]);
        }
        if self.dialog.is_some() {
            self.draw_dialog(frame);
        }
    }
    fn draw_dialog(&mut self, frame: &mut Frame) {
        let area = ui::centered(frame.area(), 68, 22);
        frame.render_widget(Clear, area);
        frame.render_widget(ui::panel("", true), area);
        let inner = area.inner(Margin::new(2, 1));
        let rows = Layout::vertical([
            Constraint::Min(4),
            Constraint::Length(3),
            Constraint::Length(4),
            Constraint::Length(3),
        ])
        .split(inner);
        let current = self.config.as_ref().map(|config| {
            format!(
                "Current: {}{}\nEdit or replace the URL; clear it to disconnect.",
                crate::config::redact_database_url(&config.database_url),
                config
                    .tls_ca_cert
                    .as_ref()
                    .map(|path| format!("\nCA certificate: {}", path.display()))
                    .unwrap_or_default()
            )
        });
        let connection = format!(
            "SQL connection URL\nPostgres, SQLite, MySQL/MariaDB, libSQL/Turso.\n{}\nSaved in config.toml (0600 on Unix); server TLS is verified.\nCtrl+R show/hide | Ctrl+V paste | Ctrl+A select | Ctrl+Z/Y undo",
            current
                .as_deref()
                .unwrap_or("Turso token: TURSO_AUTH_TOKEN or ?authToken=... in URL.")
        );
        let certificate;
        let (description, editable, apply) = match &self.dialog {
            Some(Dialog::Connection) => (
                connection.as_str(),
                true,
                if self.config.is_some() {
                    "Save"
                } else {
                    "Connect"
                },
            ),
            Some(Dialog::Certificate(config)) => {
                certificate = format!(
                    "TLS CA certificate required\nServer: {}\nIts certificate is not trusted by this system.\nEnter the path to the PEM CA certificate (~ allowed).\nIt is saved with the URL in config.toml.",
                    crate::config::redact_database_url(&config.database_url)
                );
                (certificate.as_str(), true, "Connect")
            }
            Some(Dialog::Filter) => (
                "Filter the browser by name, scope, author or file path.\nClear the field to show every item.",
                true,
                "Apply",
            ),
            Some(Dialog::Remove(action)) => {
                let text = match action {
                    Action::RemoveSkill(skill) => format!(
                        "Remove skill {} [{}] from the archive?\nAll {} files and saved versions are deleted from the database. Local copies stay, and sync will not upload them again unless they change.\nEnter removes. Esc keeps it.",
                        skill.name,
                        skill.scope,
                        skill.files.len()
                    ),
                    Action::RemoveInstructions(set) => format!(
                        "Remove the instruction files of {} [{}] from the archive?\nAll {} archived files are deleted from the database. Local files stay, and sync will not upload them again unless they change.\nEnter removes. Esc keeps them.",
                        set.name,
                        set.scope,
                        set.files.len()
                    ),
                    Action::RemoveProject(project) => format!(
                        "Remove project {} and its {} sessions from the archive?\nTranscripts are deleted from the database. Local transcripts stay, and sync will not upload them again unless they change.\nEnter removes. Esc keeps them.",
                        project.name, project.sessions
                    ),
                    _ => String::new(),
                };
                frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), rows[0]);
                ("", false, "Remove")
            }
            Some(Dialog::Overwrite(request)) => {
                let target = request.skill_name.as_deref().map_or_else(
                    || "these instruction files".to_owned(),
                    |name| format!("skill {name}"),
                );
                frame.render_widget(Paragraph::new(format!("Replace differing local files for {target}?\nEnter pulls them. Esc keeps the local files.")).wrap(Wrap { trim: false }), rows[0]);
                ("", false, "Overwrite")
            }
            _ => (
                "Alt+1 Skills | Alt+2 Instructions | Alt+3 History\nTab / Shift+Tab: browser and plain-text reader\nArrows: navigate / expand / collapse | Enter: open | Esc: back\nF5: sync all | Esc during sync: cancel and roll back\nF2: change or clear the database connection\nF6: push | F7: pull | Delete: remove remote item\nHistory F8: toggle selected project visibility\nCtrl+S: sync all | F3: refresh | /: filter\nReader: mouse drag / Shift+arrows, Ctrl+A, Ctrl+C\nCtrl+Q: quit after running work completes",
                false,
                "Close",
            ),
        };
        if !description.is_empty() {
            frame.render_widget(
                Paragraph::new(description).wrap(Wrap { trim: false }),
                rows[0],
            );
        }
        if editable {
            self.geometry.field = rows[1];
            ui::field(frame, &mut self.input, "", rows[1], self.dialog_focus == 0);
        }
        frame.render_widget(
            Paragraph::new(&*self.status)
                .style(Style::default().fg(if self.status.starts_with("Error:") {
                    Color::LightRed
                } else {
                    ui::MUTED
                }))
                .wrap(Wrap { trim: false }),
            rows[2],
        );
        let buttons = Layout::horizontal([
            Constraint::Length(15),
            Constraint::Length(14),
            Constraint::Min(0),
        ])
        .split(rows[3]);
        self.geometry.apply = buttons[0];
        self.geometry.cancel = buttons[1];
        ui::button(frame, apply, buttons[0], self.dialog_focus == 1);
        ui::button(frame, "Esc Cancel", buttons[1], self.dialog_focus == 2);
    }
}
