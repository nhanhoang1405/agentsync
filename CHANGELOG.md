# Changelog

All notable changes to AgentSync are documented in this file.

## Unreleased

### Added

- Terminal skill trees with individual file reading, plain-text conversations, mouse selection and clipboard support.
- Noninteractive `agentsync sync-all` with timestamp-based bidirectional synchronization.
- SQLite, MySQL/MariaDB and libSQL/Turso backends alongside Postgres.
- Turso authentication through `TURSO_AUTH_TOKEN` or the connection URL.
- Cargo installation from GitHub source, replacing GUI installers and release downloads.
- F2 Database dialog to change, reveal, or clear the saved database connection.
- TLS CA certificate prompt when a PostgreSQL or MySQL/MariaDB server certificate is untrusted or the saved CA file is missing.
- Claude Code session sync includes subagent transcripts and tool results, and restores sessions into the local checkout's Claude project folder on other devices.
- Claude session titles (custom and generated).
- Instructions tab (Alt+2) and sync for the global `CLAUDE.md` and each project's root and nested `CLAUDE.md`, `CLAUDE.local.md` and `AGENTS.md` files, with push, pull and archive removal.
- Delete in the remote trees removes your own skill or project sessions from the archive. Removals are recorded so other devices do not upload unchanged local copies again.
- Sessions with no activity on any device for 30 days are removed from the archive and from local disk on every sync.
- `enable-autostart` and `disable-autostart` start the background worker at login through systemd on Linux and Task Scheduler on Windows.
- The status bar shows the last sync, the next one and whether background sync is running.
- Memory tab (Alt+3) and sync for the notes sessions keep about a project. Deleted notes are deleted on the other devices too, and `MEMORY.md` is merged.
- Config tab (Alt+4) and sync for `agents`, `commands`, `rules`, `output-styles`, `workflows`, `themes`, `keybindings.json` and the portable part of `settings.json`. It also shows how to install enabled plugins that this device lacks. History moves to Alt+5.
- Old copies: a sync keeps the instruction, memory and configuration files it replaces, up to 10 per file, and transcripts whose ending would be lost. F4 lists and restores them.
- F9 excludes a History project from sync on every device.
- `remove-codex-data` permanently deletes Codex files left in an archive, after showing them and asking.

### Changed

- Instruction files follow the side that changed since the last sync instead of the newest date. SQLite, MySQL and libSQL archives move to schema version 2, which older versions refuse.
- Skills and `AGENTS.md` files move from the archive label `codex` to the common one. Update every device together: an older version uploads renamed files again.
- Background sync runs every 6 hours instead of every 30 minutes. The time is saved, so an overdue sync runs right after a start or wake, and a failed one is retried after 15 minutes.
- Sync leaves `AGENTS.md` and project skill files that Git tracks to Git.
- Sync downloads only files that changed instead of the whole archive.
- Claude Code's managed `synced`, `.system` and `.trash` skill folders are no longer synced. Trash uploaded by earlier versions is removed from the archive.
- Replaced the Tauri/web GUI with a Rust terminal interface and URL-only connection setup.
- Preserved Postgres skill-version archives when synchronizing partial skill changes.
- Limited legacy skill snapshot seeding to newly inserted versions so repeated schema initialization preserves history.

### Fixed

- Prompts typed on two devices are merged in `history.jsonl`. Previously the newest file replaced the other one.
- Synced sessions now appear in `claude --resume` when a leftover folder from another device exists, or when Claude Code has never run in the local clone. Sessions already restored to the wrong folder are moved on the next sync.
- Sessions from other devices are no longer restored into a parent directory's project.
- On Windows, sessions are restored into the folder Claude Code reads, and projects are matched by their Git remote.
- A symbolic link in place of an instruction file no longer makes the whole sync fail.
- Updated files keep their permissions.
- A new device receives the skills, instructions and memory of its projects in the first sync instead of the second.
- Downloading many files from a SQLite or libSQL archive no longer reads the whole archive for each file.
- SQLite archives at absolute paths, including saved connections, now open on Windows.

### Removed

- Codex support. AgentSync now reads and syncs only Claude Code skills (`~/.claude/skills`, `.claude/skills`) and sessions. Codex sessions already in an archive stay there, unlisted, until you remove them.
- Codex MCP tool resources, `$CODEX_HOME` and the global Codex `AGENTS.md`.

## Earlier desktop development

### Added

- Local and remote skill removal, including deletion of individual remote versions.
- Immutable remote skill versions with version browsing, content previews, and version-specific pulls.
- One-click pulling of the latest remote versions for all skills already installed locally.
- Upload and download indicators for local skills and workspace history that differs from remote state.
- Skill cleanup that removes versions older than one month while preserving each skill's newest version.
- Workspace history cleanup that removes local and remote sessions older than three months.

### Changed

- Simplified the workspace navigation header by removing the redundant Projects label.
