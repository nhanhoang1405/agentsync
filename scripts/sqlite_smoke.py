"""End-to-end SQLite CLI and TUI sync using isolated files and no server."""
import fcntl
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time
import tomllib
from urllib.parse import unquote

from fixtures import fixture
from pty_session import TuiSession

BINARY = Path(os.environ.get("AGENTSYNC_BINARY", "target/debug/agentsync")).resolve()


def main():
    with tempfile.TemporaryDirectory(prefix="agentsync-sqlite-") as directory:
        home, project, skill, session = fixture(directory)
        archive = Path(directory) / "archive.db"
        url = f"sqlite://{archive}"
        env = {**os.environ, "CODEX_HOME": str(home), "CLAUDE_CONFIG_DIR": str(Path(directory) / "claude"), "XDG_CONFIG_HOME": str(Path(directory) / "config"), "AGENTSYNC_DATABASE_URL": url}

        def sync():
            return subprocess.check_output([BINARY, "sync-all"], env=env, cwd=project, text=True)

        assert "Uploaded: 5" in sync()
        with sqlite3.connect(archive) as db:
            assert db.execute("SELECT count(*) FROM agentsync_resources").fetchone()[0] == 5
            assert db.execute("SELECT email FROM agentsync_users").fetchone()[0] == "sqlite@local"
            assert db.execute("SELECT count(*) FROM agentsync_resources WHERE kind='histories' AND visibility<>'private'").fetchone()[0] == 0
        assert "Uploaded: 0" in sync()
        newer = b"newer remote SQLite skill\n"
        with sqlite3.connect(archive) as db:
            db.execute("UPDATE agentsync_resources SET content=?,content_sha256=?,source_modified_at=?,sync_version=sync_version+1 WHERE scope='global' AND path='skills/sample/SKILL.md'", (newer, hashlib.sha256(newer).hexdigest(), int((time.time() + 10) * 1_000_000)))
        assert "Downloaded: 1" in sync()
        assert (skill / "SKILL.md").read_bytes() == newer
        (skill / "SKILL.md").write_text("newer local SQLite skill")
        stamp = time.time() + 30
        os.utime(skill / "SKILL.md", (stamp, stamp))
        assert "Uploaded: 1" in sync()
        session.unlink()
        sync()
        assert session.is_file()
        # A relative URL saved by the TUI must still target the same archive in another cwd.
        with TuiSession(BINARY, env={"CODEX_HOME": str(home), "AGENTSYNC_DATABASE_URL": "", "AGENTSYNC_CLIPBOARD": "internal"}, cwd=project) as s:
            s.wait_for("sample [global]")
            s.send(b"\x13")
            s.wait_for("SQL connection URL")
            s.paste("sqlite://../archive.db")
            s.send(b"\r")
            s.wait_absent("SQL connection URL", timeout=20)
            s.wait_for("Uploaded: 0", timeout=20)
            saved = s.config_dir / "agentsync/config.toml"
            assert saved.exists()
            saved_url = tomllib.loads(saved.read_text())["database_url"]
            saved_path = unquote(saved_url.removeprefix("sqlite://").split("?", 1)[0])
            assert Path(saved_path).is_absolute() and Path(saved_path).resolve() == archive
            saved_env = {**env, "XDG_CONFIG_HOME": str(s.config_dir), "AGENTSYNC_DATABASE_URL": ""}
            result = subprocess.check_output([BINARY, "sync-all"], env=saved_env, cwd=directory, text=True)
            # Changing cwd may discover an additional local project history scope.
            assert "Uploaded: 0" in result or "Uploaded: 1" in result, result
            s.send(b"\x11")
            s.wait_exit()
        # Hash checks also apply to the new storage backend.
        (skill / "helper.txt").unlink()
        with sqlite3.connect(archive) as db:
            db.execute("UPDATE agentsync_resources SET content_sha256=? WHERE path='skills/sample/helper.txt'", ("0" * 64,))
        failed = subprocess.run([BINARY, "sync-all"], env=env, cwd=project, text=True, capture_output=True)
        assert failed.returncode != 0 and "integrity check" in failed.stderr
        assert not (skill / "helper.txt").exists()
    cross_agent()
    print("SQLite smoke passed: sync, archive integrity, Claude/Codex sharing, detached worker")


def cross_agent():
    with tempfile.TemporaryDirectory(prefix="agentsync-cross-agent-") as directory:
        root = Path(directory)
        source = root / "source"
        codex, project, _, codex_session = fixture(source)
        git_config = '[remote "origin"]\nurl = https://example.com/team/shared.git\n'
        subprocess.run(["git", "init", "--quiet", project], check=True)
        (project / ".git/config").write_text(git_config)
        claude = source / "claude"
        claude_skill = claude / "skills/claude-skill/SKILL.md"
        claude_skill.parent.mkdir(parents=True)
        claude_skill.write_text("# Claude skill")
        scoped_skill = project / ".claude/skills/scoped/SKILL.md"
        scoped_skill.parent.mkdir(parents=True)
        scoped_skill.write_text("# Claude project skill")
        legacy_skill = project / ".codex/skills/legacy/SKILL.md"
        legacy_skill.parent.mkdir(parents=True)
        legacy_skill.write_text("# Existing Codex project skill")
        claude_session = claude / "projects/original-checkout/shared.jsonl"
        claude_session.parent.mkdir(parents=True)
        messages = [
            {"type": "user", "sessionId": "shared", "cwd": str(project),
             "timestamp": "2026-01-01T00:01:00Z", "message": {"content": "Claude fixture conversation"}},
            {"type": "assistant", "sessionId": "shared", "cwd": str(project),
             "timestamp": "2026-01-01T00:01:03Z",
             "message": {"content": [{"type": "thinking", "thinking": "hidden"},
                                     {"type": "text", "text": "Claude fixture answer"}]}},
        ]
        claude_session.write_text("".join(json.dumps(row) + "\n" for row in messages))
        archive = root / "archive.db"
        url = f"sqlite://{archive}"
        env = {**os.environ, "CODEX_HOME": str(codex), "CLAUDE_CONFIG_DIR": str(claude),
               "XDG_CONFIG_HOME": str(source / "config"), "AGENTSYNC_DATABASE_URL": url}

        def command(*args, cwd=project, command_env=env):
            return subprocess.check_output([BINARY, *args], env=command_env, cwd=cwd, text=True)

        assert "Uploaded: 10" in command("sync-all")
        assert (codex / "skills/claude-skill/SKILL.md").read_text() == "# Claude skill"
        assert (claude / "skills/sample/SKILL.md").is_file()
        assert (project / ".agents/skills/scoped/SKILL.md").is_file()
        assert (project / ".claude/skills/project-skill/SKILL.md").is_file()
        assert "Uploaded: 0 | Downloaded: 0" in command("sync-all")
        claude_legacy = project / ".claude/skills/legacy/SKILL.md"
        assert claude_legacy.read_bytes() == legacy_skill.read_bytes()
        claude_legacy.write_text("# Edited in Claude")
        stamp = time.time() + 10
        os.utime(claude_legacy, (stamp, stamp))
        assert "Uploaded: 1" in command("sync-all")
        assert legacy_skill.read_text() == "# Edited in Claude"
        with sqlite3.connect(archive) as db:
            histories = db.execute("SELECT agent, path, visibility FROM agentsync_resources WHERE kind='histories'").fetchall()
            assert histories.count(("claude", "claude/projects/original-checkout/shared.jsonl", "private")) == 2
            assert histories.count(("codex", "sessions/fixture.jsonl", "private")) == 2

            assert db.execute("SELECT path FROM agentsync_resources WHERE path LIKE '%/legacy/SKILL.md'").fetchall() == [
                (".codex/skills/legacy/SKILL.md",),
            ]

        project.rename(source / "old-checkout")
        destination = root / "destination"
        checkout = destination / "renamed-checkout"
        (checkout / ".git").mkdir(parents=True)
        subprocess.run(["git", "init", "--quiet", checkout], check=True)
        (checkout / ".git/config").write_text(git_config)
        dest_codex, dest_claude = destination / "codex", destination / "claude"
        dest_codex.mkdir()
        dest_claude.mkdir()
        dest_env = {**env, "CODEX_HOME": str(dest_codex), "CLAUDE_CONFIG_DIR": str(dest_claude),
                    "AGENTSYNC_BACKGROUND": "on", "AGENTSYNC_CLIPBOARD": "internal"}

        with TuiSession(BINARY, env=dest_env, cwd=checkout) as session:
            worker_env = {**dest_env, "XDG_CONFIG_HOME": str(session.config_dir)}
            session.wait_for("0 items")
            session.send(b"\x13")
            session.wait_for("Uploaded: 0", timeout=20)
            assert (dest_codex / "sessions/fixture.jsonl").read_bytes() == codex_session.read_bytes()
            synced_claude = dest_claude / claude_session.relative_to(claude)
            assert synced_claude.read_bytes() == claude_session.read_bytes()
            assert (checkout / ".claude/skills/scoped/SKILL.md").is_file()
            assert (checkout / ".agents/skills/legacy/SKILL.md").read_text() == "# Edited in Claude"
            session.send(b"\x1b3")
            session.wait_for("renamed-checkout (2 chats)")
            session.send(b"\r")
            session.wait_for("[claude] Claude fixture conversation")
            session.wait_for("[codex] Fixture conversation")
            session.send(b"\r")
            session.wait_for("Claude fixture answer")
            session.send(b"\x11")
            session.wait_exit()
            lock = session.config_dir / "agentsync/background.lock"
            with lock.open("rb") as worker_lock:
                try:
                    fcntl.flock(worker_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    pass
                else:
                    raise AssertionError("Background worker exited with the TUI")
                assert "will stop" in command("stop-background", cwd=checkout, command_env=worker_env)
                deadline = time.monotonic() + 5
                while True:
                    try:
                        fcntl.flock(worker_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        break
                    except BlockingIOError:
                        assert time.monotonic() < deadline, "Background worker did not stop"
                        time.sleep(0.05)


if __name__ == "__main__":
    main()
