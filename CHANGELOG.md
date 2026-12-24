# Changelog

All notable changes to AgentSync are documented in this file.

## Unreleased

### Added

- Terminal skill trees with individual file reading, plain-text conversations, mouse selection and clipboard support.
- Noninteractive `agentsync sync-all` with timestamp-based bidirectional synchronization.
- SQLite, MySQL/MariaDB and libSQL/Turso backends alongside Postgres.
- Turso authentication through `TURSO_AUTH_TOKEN` or the connection URL.
- Cargo installation from GitHub source, replacing GUI installers and release downloads.
- F2 Config dialog to change, reveal, or clear the saved database connection.
- TLS CA certificate prompt when a PostgreSQL or MySQL/MariaDB server certificate is untrusted or the saved CA file is missing.
- Claude Code session sync includes subagent transcripts and tool results, and restores sessions into the local checkout's Claude project folder on other devices.
- Claude session titles (custom and generated).
- AGENTS.md tab (Alt+2) and sync for the global `$CODEX_HOME/AGENTS.md` and each project's root and nested `AGENTS.md` files, with push, pull and archive removal. History moves to Alt+3.
- Delete in the remote trees removes your own skill or project sessions from the archive. Removals are recorded so other devices do not upload unchanged local copies again.
- Sessions with no activity on any device for 30 days are removed from the archive and from local disk on every sync.

### Changed

- Claude Code's managed `synced` and `.system` skill folders are no longer synced.

- Replaced the Tauri/web GUI with a Rust terminal interface and URL-only connection setup.
- Preserved Postgres skill-version archives when synchronizing partial skill changes.
- Limited legacy skill snapshot seeding to newly inserted versions so repeated schema initialization preserves history.

### Fixed

- Synced sessions now appear in `claude --resume` when a leftover folder from another device exists, or when Claude Code has never run in the local clone. Sessions already restored to the wrong folder are moved on the next sync.
- Sessions from other devices are no longer restored into a parent directory's project.
- SQLite archives at absolute paths, including saved connections, now open on Windows.

### Removed

- Codex support. AgentSync now reads and syncs only Claude Code skills (`~/.claude/skills`, `.claude/skills`) and sessions. Codex sessions already in an archive stay there but are no longer listed, downloaded or counted. Archived skills keep their original namespace, so they still sync into Claude Code.
- Codex MCP tool and `AGENTS.md` instruction resource types.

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
