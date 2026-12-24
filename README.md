# AgentSync

A Rust terminal app for browsing and synchronizing Claude Code skills, instruction files, memory, settings and conversation history. Navigate with arrows, Tab, Enter, and the mouse. AgentSync uses your terminal's colors and works with PostgreSQL, SQLite, MySQL, MariaDB, and libSQL/Turso.

## Run

Requires Rust 1.88 or newer, a C compiler for bundled SQLite, and a terminal of at least **72 × 26** characters. A larger terminal gives the skill reader and session lists more room.

```sh
cargo run --release --locked
```

Install directly from GitHub:

```sh
cargo install --git https://github.com/nhanhoang1405/agentsync --branch main --locked
agentsync
```

To install the executable from a local checkout:

```sh
cargo install --path . --locked
agentsync
```

Keep Cargo's bin directory on your `PATH` (`~/.cargo/bin` on Linux and macOS, `%USERPROFILE%\.cargo\bin` on Windows). Run the GitHub install command again with `--force` to update an existing installation.

Start without a database to browse local skills and conversations. To try sync without a database server, enter `sqlite://agentsync.db` in the connection dialog.

## Connect

Select **Remote skills** or initiate a sync, push, or pull. Enter a SQL connection URL in the dialog. AgentSync checks the connection, creates or upgrades the archive schema, and saves the URL under the platform config directory (normally `~/.config/agentsync/config.toml` on Linux, respecting `XDG_CONFIG_HOME`). The saved file can contain credentials and uses mode `0600` on Unix. Percent-encode special characters in URL credentials.

Press **F2** or click **F2 Database** to change the connection later. The dialog starts with the active URL masked; Ctrl+R shows or hides it. Saving a different URL validates it, migrates the new archive, saves it, and reloads the remote panes. Clearing the field and saving removes the saved URL and stops the background worker. `AGENTSYNC_DATABASE_URL` and `--database-url` still take precedence over the saved file at the next launch.

| Backend | URL example |
| --- | --- |
| PostgreSQL | `postgres://user:password@host:5432/agentsync` (also `postgresql://`) |
| SQLite | `sqlite://agentsync.db` or `sqlite:///absolute/path/agentsync.db` |
| MySQL 8.0.16+ | `mysql://user:password@host:3306/agentsync` |
| MariaDB 10.6+ | `mariadb://user:password@host:3306/agentsync` |
| libSQL/Turso | `libsql://your-database.turso.io` |

Supply a connection without saving it using `--database-url` or the environment:

```sh
export AGENTSYNC_DATABASE_URL='postgres://user:password@localhost:5432/agentsync'
agentsync
agentsync sync-all
```

SQLite creates a file when its parent directory exists. Use `?mode=rw` to require an existing file. SQLite needs a writable, persistent archive. Saved relative paths become absolute when you connect. Sharing a local SQLite archive requires sharing or moving the file.

For Turso, use a database auth token with write permissions:

```sh
export TURSO_AUTH_TOKEN='your-turso-database-auth-token'
agentsync sync-all --database-url 'libsql://your-database.turso.io'
```

The TUI accepts the same URL. The environment token stays out of the saved file. A URL parameter `authToken` or `auth_token` overrides the environment and is saved with the URL. libSQL verifies HTTPS. Plain HTTP is available for loopback development servers.

PostgreSQL and MySQL/MariaDB derive your archive identity from the authenticated database login and reuse an existing matching author where possible. Devices using the same login share resources. SQLite uses `sqlite@local`, and libSQL uses `libsql@remote` within the archive. Database or filesystem credentials control access to the archive itself.

PostgreSQL uses the operating system's TLS trust. MySQL/MariaDB verifies certificates and hostnames using bundled public certificate roots. Use `?ssl-mode=DISABLED` only for an explicitly configured plaintext development server.

If a PostgreSQL or MySQL/MariaDB server's certificate is not trusted, the TUI asks for the path to a PEM CA certificate (`~` is allowed), retries the connection, and saves the canonical path as `tls_ca_cert` in `config.toml`. It asks again at startup or on the next connection if that file is moved. F2 shows the saved CA, and a new URL keeps it. Without the TUI, set `AGENTSYNC_TLS_CA_CERT=/path/to/ca.pem`; it overrides the saved path and also applies with `--database-url`. libSQL/Turso uses its own TLS roots and does not prompt.

## Browse skills and projects

| Control | Action |
| --- | --- |
| Alt+1 to Alt+5 | Skills / instructions / memory / config / history |
| Tab / Shift+Tab | Cycle the visible panes or dialog controls |
| Arrows / Enter / Esc | Navigate, open, go back, or dismiss a dialog |
| F2 | Change or clear the database connection |
| F4 | List and restore old copies of the selected files, or of the sessions of a History project |
| F5 | Sync everything |
| Ctrl+S | Sync all from any workbench tab |
| F6 / F7 | Push the selected local skill or set of files / pull the selected remote one |
| F8 | Toggle visibility of the selected History project (private by default) |
| F9 | Never sync the selected History project, or sync it again |
| Delete | Remove your selected remote skill, set of files or project from the archive, after confirmation |
| F3 / `/` | Refresh / filter by name, scope, author or file path |
| Ctrl+A / Shift+arrows / Ctrl+C | Select all / select text / copy |
| Ctrl+V / Ctrl+Z / Ctrl+Y | Paste / undo / redo in editable fields |
| F1 | Help |
| Esc during sync | Cancel and roll back the current sync |
| Ctrl+Q | Quit the TUI after its current operation |

The Skills tab stacks the local and remote trees beside one reader. Each tree scrolls independently. Hidden files and metadata files stay out of the browser and still sync. Enter or Right expands skill folders. Selecting a file loads that file in the plain-text reader. F6 and F7 synchronize the entire skill. The Instructions, Memory and Config tabs use the same layout: one entry for the global files and one per project, expanding to its files; F6 and F7 push or pull all files of the selected entry. History lists local projects on the left and remote projects on the right. Each project occupies one line with its Claude Code session count. F8 shares or hides the project name and count with other authors in the same database. Transcripts stay private and continue to sync. Delete removes your own selected remote skill (all files and saved versions), remote instructions, memory or config (every archived file of that scope), or remote project (its sessions, including their copies in the global archive) from the database after a confirmation. Old copies of the removed files go with them. Local copies are kept. Sync does not upload them again until one of their files changes after the removal, or until the skill or session reaches the archive again from an explicit push or another device's newer edit. Every tab retains its last results in memory while refreshing.

### Mouse

- Click tabs and toolbar buttons to switch views and run actions.
- Click a folder to toggle it or a file to read it. Click a project to select it.
- Click or drag in the reader to position the cursor or select text. Scroll the panel under the pointer. Shift+wheel scrolls horizontally.

## Copy and paste

Ctrl+C copies selected text, the whole text field if there is no selection, or the selected browser label. It silently writes to the terminal's system clipboard via OSC 52 and keeps an internal copy. The terminal must allow OSC 52 clipboard writes.

Ctrl+V reads the desktop clipboard when available and falls back to the internal copy. Set `AGENTSYNC_CLIPBOARD=internal` to use the internal clipboard alone. Terminal paste shortcuts such as Ctrl+Shift+V also work. Bracketed paste is supported, and single-line inputs strip line breaks.

## What syncs

`agentsync sync-all` synchronizes your own skills, instructions, memory, configuration and histories in both directions. It uses the same connection as the TUI, prints upload, download, metadata, unchanged, and conflict counts, and exits nonzero on failure. The TUI runs sync operations in the background while you browse.

| Scope | Skills | Instructions | Memory | History |
| --- | --- | --- | --- | --- |
| Global | `$CLAUDE_CONFIG_DIR/skills` (excluding Claude-managed `.system`, `synced` and `.trash`) | `$CLAUDE_CONFIG_DIR/CLAUDE.md` | None | `$CLAUDE_CONFIG_DIR/history.jsonl`, `$CLAUDE_CONFIG_DIR/projects/*/*.jsonl` and each session's `subagents/` and `tool-results/` files |
| Project | `.claude/skills` | `CLAUDE.md`, `CLAUDE.local.md` and `AGENTS.md` at the project root and in subfolders, and `.claude/CLAUDE.md` | `$CLAUDE_CONFIG_DIR/projects/*/memory`, the notes sessions keep about a project | Sessions recorded under the project |

`CLAUDE_CONFIG_DIR` defaults to `~/.claude`. Project instruction discovery skips hidden folders, nested Git repositories and `node_modules`, `target`, `dist`, `vendor`, `venv` and `__pycache__`. New instruction files are archived as private. Memory is always private.

Memory belongs to a repository: worktrees share the folder of their main checkout, and every clone of the same Git remote gets the same notes. A project without a Git remote is matched by its folder name, so its memory is skipped when two folders on one device share that name. AgentSync leaves memory alone when its folder is a symbolic link or `settings.json` sets `autoMemoryDirectory`.

Configuration covers these files in `$CLAUDE_CONFIG_DIR` and is always private:

- `agents/`, `commands/`, `rules/`, `output-styles/`, `workflows/`, `themes/` and `keybindings.json`.
- From `settings.json` only `theme`, `editorMode`, `model`, `modelSettings`, `effortLevel`, `alwaysThinkingEnabled`, `attribution` and `enabledPlugins`. All other settings, such as `env`, `permissions` and `hooks`, stay on the device and are never changed by a sync. A `settings.json` that is not valid JSON is left alone until you correct it.

Plugins themselves do not sync. If the settings enable one that this device lacks, the Config tab shows the command that installs it.

Files behind a symbolic link, such as a `CLAUDE.md` linked into a dotfiles repository, are neither uploaded nor replaced.

Credentials, `~/.claude.json` and MCP tokens never sync. The archive is not encrypted, so anyone with access to the database can read everything in it, including secrets that appear in a transcript or a note.

Projects come from the working directories recorded in Claude Code transcripts and the current directory. The Git remote identifies matching checkouts across devices, with a directory-name fallback. Each transcript keeps its original JSONL format.

Codex is no longer supported. Earlier versions stored skills and `AGENTS.md` files under the label `codex`; the first connection of this version renames them, so **update every device at the same time**. Older versions refuse a SQLite, MySQL or libSQL archive after that. With PostgreSQL they keep running but upload the renamed files again, which the next connection of this version cleans up. Codex transcripts and other Codex-only files stay in the archive, unlisted, until you run `agentsync remove-codex-data`. It shows what it found and deletes it permanently after you confirm.

Claude Code lists sessions by the folder under `projects/` named after the working directory, so a checkout at a different path on another device would not see them. AgentSync therefore restores the project's Claude transcripts, subagent transcripts, and tool results into the matching checkout's folder so `claude --resume` finds them. Git clones next to a known project count as checkouts even if Claude Code has never run in them. Sessions that are already in another device's folder move to the checkout's folder on the next sync; a session whose own working directory exists on this device stays put. Matching uses the session file name, so the restored copy is not uploaded again. Sessions for projects without a local checkout keep their original folder. Paths written inside a transcript are not rewritten. Claude chat history outside Claude Code is outside these local paths.

Sessions with no activity on any device for 30 days are deleted from the archive **and from this device** on every sync, including their subagent transcripts and tool results. Activity is the newest modification time of any of the session's files. The removal is recorded, so other devices do not upload the session again. This applies even if Claude Code's `cleanupPeriodDays` is longer. `history.jsonl` is kept.

Files that Git tracks in a checkout are left to Git: sync skips tracked instruction and `.claude/skills` files, so it never replaces one branch's version with another's. They are also hidden from the local lists.

### Which copy wins

| Files | When both sides differ |
| --- | --- |
| Instructions, memory and configuration | The side that changed since the last sync wins, whatever the dates say. If both changed, the newest wins and the other copy is kept. |
| `MEMORY.md` | Entries added and removed on either device are combined. |
| `history.jsonl` | Merged line by line, so prompts typed on different devices are all kept. |
| Transcripts | The newest wins. The other copy is kept if it holds lines the newest lacks. |
| Skills | The newest wins, with the remote copy winning ties. |

The first time a device syncs instructions, memory and configuration, the archive wins and the local copies it replaces are kept.

Every copy of an instruction, memory or configuration file that a sync replaces or deletes stays in the archive, up to 10 per file. Press F4 on a file, a set of files or a History project to list them. Restoring one makes it the current copy on every device and keeps the copy it replaces. Select the whole set to find files that no longer exist.

Missing files copy in either direction. Memory is the exception: deleting a note on one device deletes it on the others, unless it was edited there since. If all notes of a project are gone, sync treats that as an accident and restores them. Any other deleted file comes back; use Delete in the remote tree to remove it from the archive.

Sync compares hashes first and downloads only the files that changed. Existing skill visibility is kept. New skills default to private and history is always private. Individual pull prompts before overwriting conflicting local files. Paths, symlinks, and SHA-256 hashes are checked during restore. Cancel rolls back the active SQL transaction and restores changed local files. A cancellation during a database request takes effect when the request returns. Once commit starts, the operation finishes.

### Projects that never sync

Press F9 on a project in History to stop syncing it on every device: its skills, instructions, memory, sessions and prompts. Files already in the archive stay there until you remove the project with Delete, and prompts already in the archived `history.jsonl` stay in it. Press F9 again to resume.

Sessions and prompts are matched by their working directory. While at least one project is excluded, those from a directory that no longer exists and that AgentSync has never seen stay on the device too, because they may belong to the excluded project.

### Background sync

Once a connection is configured, opening AgentSync starts one detached worker per config directory. It runs the same `sync-all` operation once 6 hours have passed since the last successful sync, including one started with F5 or `sync-all`. Time spent asleep or switched off counts, so an overdue sync runs as soon as the worker starts or the device wakes. A failed sync is retried after 15 minutes. Ctrl+Q closes the TUI while the worker continues. The status bar shows the last sync, the next one and whether a worker is running. Logs go to `background.log` and the last result to `sync-status.json`, both next to `config.toml`.

```sh
agentsync start-background  # Start the worker without opening the TUI.
agentsync stop-background   # Stop after any current sync finishes.
agentsync background        # Run in the foreground for a service manager.
agentsync enable-autostart  # Start the worker now and at every login.
agentsync disable-autostart # Undo enable-autostart and stop the worker.
```

The worker inherits environment variables from the process that starts it. Restart it to pick up environment changes. Use `AGENTSYNC_BACKGROUND=off agentsync` to open the TUI without starting a worker. 

`enable-autostart` installs a systemd user service on Linux and a scheduled task on Windows. It uses the saved connection, so connect in the TUI first. On Linux, the service keeps the current `CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME` and `AGENTSYNC_TLS_CA_CERT`. Credentials from the environment, such as `TURSO_AUTH_TOKEN`, are not copied into it; save them with the URL instead. Run the command again after moving the executable. Without autostart, open AgentSync or start the worker again after a reboot.

## Validate

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --locked
python3 scripts/tui_smoke.py
python3 scripts/sqlite_smoke.py
python3 scripts/worker_smoke.py
```

The Unix smoke tests use isolated agent homes and a pseudo-terminal. SQLite needs no external server.

For PostgreSQL development:

```sh
docker compose up -d --wait postgres
export AGENTSYNC_DATABASE_URL='postgres://agentsync:agentsync-dev-only@localhost:55432/agentsync'
cargo run --locked -- sync-all
```

Use a disposable database for each optional server smoke test:

```sh
AGENTSYNC_TEST_DATABASE_URL='postgres://user:password@localhost/testdb' python3 scripts/sync_smoke.py
AGENTSYNC_TEST_DATABASE_URL='postgres://user:password@localhost/versiontestdb' python3 scripts/postgres_version_smoke.py
AGENTSYNC_TEST_MYSQL_URL='mysql://user:password@localhost/testdb?ssl-mode=DISABLED' cargo test --locked mysql_contract -- --ignored
AGENTSYNC_TEST_MYSQL_URL='mysql://user:password@localhost/smokedb?ssl-mode=DISABLED' python3 scripts/sql_server_smoke.py
AGENTSYNC_TEST_LIBSQL_URL='http://127.0.0.1:8080' cargo test --locked libsql_storage_contract -- --ignored
AGENTSYNC_TEST_LIBSQL_URL='http://127.0.0.1:8081' python3 scripts/libsql_smoke.py
```

## Code layout

- `src/main.rs` handles command-line dispatch, `src/background.rs` runs the worker, `src/schedule.rs` decides when a sync is due and `src/autostart.rs` starts the worker at login.
- `src/workspace.rs` finds the files on this device that take part in a sync.
- `src/documents.rs` syncs instructions, memory and configuration by comparing both sides with their last shared copy, which `src/manifest.rs` records.
- `src/exclusion.rs` matches sessions and prompts to projects that never sync.
- `src/merge.rs` merges files that several devices add to.
- `src/tui/` handles terminal setup, workbench navigation, dialogs, and clipboard.
- `src/agent/` handles Claude Code file layout and resource I/O.
- `src/history.rs` reads Claude Code JSONL transcripts.
- `src/sessions.rs` decides which checkout a session belongs to and expires idle sessions.
- `src/service.rs` implements sync, archive visibility, and shared project browsing.
- `src/db/` and `migrations/` implement storage for each database.
