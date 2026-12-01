# AgentSync

A Rust terminal app for browsing and synchronizing Codex and Claude Code skills and conversation history. Navigate with arrows, Tab, Enter, and the mouse. AgentSync uses your terminal's colors and works with PostgreSQL, SQLite, MySQL, MariaDB, and libSQL/Turso.

## Run

Requires Rust 1.88 or newer, a C compiler for bundled SQLite, and a terminal of at least **72 × 26** characters. A larger terminal gives the file and conversation reader more room.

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

PostgreSQL uses the operating system's TLS trust. MySQL/MariaDB verifies certificates and hostnames using bundled public certificate roots. Use `ssl-ca` for a private CA or `?ssl-mode=DISABLED` for an explicitly configured plaintext development server. Legacy saved CA paths also work.

## Browse skills and conversations

| Control | Action |
| --- | --- |
| Alt+1 / Alt+2 / Alt+3 | Local skills / remote skills / project history |
| Tab / Shift+Tab | Switch browser and reader or cycle dialog controls |
| Arrows / Enter / Esc | Navigate, open, go back, or dismiss a dialog |
| F5 | Sync all, or sync history for the selected project |
| Ctrl+S | Sync all from any workbench tab |
| F6 / F7 | Push local skill / pull remote skill |
| F8 | Toggle push visibility (private by default) |
| F3 / `/` | Refresh / filter by name, scope, or author |
| Ctrl+A / Shift+arrows / Ctrl+C | Select all / select text / copy |
| Ctrl+V / Ctrl+Z / Ctrl+Y | Paste / undo / redo in editable fields |
| F1 | Help |
| Ctrl+Q | Quit the TUI after its current operation |

Enter or Right expands skill folders. Selecting a file loads that file in the plain-text reader. F6 and F7 synchronize the entire skill. History lists Codex and Claude Code conversations together and labels their source. **Archived sessions** contains transcripts whose checkout is unavailable or unknown.

### Mouse

- Click tabs and toolbar buttons to switch views and run actions.
- Click a folder to toggle it or a file to read it. Click a project or conversation to select it, then click again to open it.
- Click or drag in the reader to position the cursor or select text. Scroll the panel under the pointer. Shift+wheel scrolls horizontally.

## Copy and paste

Ctrl+C copies selected text, the whole text field if there is no selection, or the selected browser label. It silently writes to the terminal's system clipboard via OSC 52 and keeps an internal copy. The terminal must allow OSC 52 clipboard writes.

Ctrl+V reads the desktop clipboard when available and falls back to the internal copy. Set `AGENTSYNC_CLIPBOARD=internal` to use the internal clipboard alone. Terminal paste shortcuts such as Ctrl+Shift+V also work. Bracketed paste is supported, and single-line inputs strip line breaks.

## Sync skills and sessions

`agentsync sync-all` synchronizes your own skills and histories in both directions. It uses the same connection as the TUI, prints upload, download, metadata, unchanged, and conflict counts, and exits nonzero on failure. The TUI runs sync operations in the background while you browse.

| Scope | Resource | Codex | Claude Code |
| --- | --- | --- | --- |
| Global | Skills | `$CODEX_HOME/skills` (excluding `.system`) | `$CLAUDE_CONFIG_DIR/skills` |
| Global | History | `$CODEX_HOME/history.jsonl`, `$CODEX_HOME/sessions/**/*.jsonl` | `$CLAUDE_CONFIG_DIR/history.jsonl`, `$CLAUDE_CONFIG_DIR/projects/*/*.jsonl` |
| Project | Skills | `.agents/skills` and `.codex/skills` | `.claude/skills` |
| Project | History | Sessions recorded under the project | Sessions recorded under the project |

`CODEX_HOME` defaults to `~/.codex` and `CLAUDE_CONFIG_DIR` defaults to `~/.claude`. Skill files share one SQL archive and are mirrored to the detected agent installations. Agent-specific tools or references inside a skill still need to be available in the app that runs it.

Projects come from Codex configuration, both agents' recorded working directories, and the current directory. The Git remote identifies matching checkouts across devices, with a directory-name fallback. Each transcript keeps its original JSONL format and can be read in AgentSync alongside the other app's transcripts. Native resume depends on the originating app and its working-directory rules. Claude chat history outside Claude Code is outside these local paths.

Missing files copy in either direction. When contents differ, the newest modification time wins, with the remote copy winning ties. Existing skill visibility is kept. New skills default to private and history is always private. Deletes are local. Individual pull prompts before overwriting conflicting local skill files. Paths, symlinks, and SHA-256 hashes are checked during restore. An interrupted sync may leave earlier changes committed. Run sync again to finish.

### Background sync

Once a connection is configured, opening AgentSync starts one detached worker per config directory. It runs the same `sync-all` operation every 30 minutes, starting 30 minutes after launch. Ctrl+Q closes the TUI while the worker continues. Logs go to `background.log` next to `config.toml`.

```sh
agentsync start-background  # Start the worker without opening the TUI.
agentsync stop-background   # Stop after any current sync finishes.
agentsync background        # Run in the foreground for a service manager.
```

The worker inherits environment variables from the process that starts it. Restart it to pick up environment changes. Use `AGENTSYNC_BACKGROUND=off agentsync` to open the TUI without starting a worker. After a reboot, open AgentSync or start the worker again.

## Validate

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --locked
python3 scripts/tui_smoke.py
python3 scripts/sqlite_smoke.py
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

- `src/main.rs` handles command-line dispatch and `src/background.rs` runs scheduled sync.
- `src/tui/` handles terminal setup, workbench navigation, dialogs, and clipboard.
- `src/agent/` handles Codex and Claude Code file layout and resource I/O.
- `src/history.rs` reads both JSONL transcript formats.
- `src/service.rs` implements sync, archive visibility, and shared project browsing.
- `src/db/` and `migrations/` implement storage for each database.
