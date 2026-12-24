"""End-to-end SQLite CLI and TUI sync using isolated files and no server."""
import fcntl
import hashlib
import json
import os
import re
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile
import time
import tomllib
from urllib.parse import unquote

from fixtures import fixture
from pty_session import TuiSession

BINARY = Path(os.environ.get("AGENTSYNC_BINARY", "target/debug/agentsync")).resolve()


def single_device():
    with tempfile.TemporaryDirectory(prefix="agentsync-sqlite-") as directory:
        home, project, skill, session = fixture(directory)
        archive = Path(directory) / "archive.db"
        url = f"sqlite://{archive}"
        env = {**os.environ, "CLAUDE_CONFIG_DIR": str(home), "XDG_CONFIG_HOME": str(Path(directory) / "config"), "AGENTSYNC_DATABASE_URL": url}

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
        with TuiSession(BINARY, env={"CLAUDE_CONFIG_DIR": str(home), "AGENTSYNC_DATABASE_URL": "", "AGENTSYNC_CLIPBOARD": "internal"}, cwd=project) as s:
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
            # F2 replaces the saved connection and refreshes against the new archive.
            s.send(b"\x1bOQ")
            s.wait_for("Edit or replace the URL")
            s.send(b"\x01\x7f")
            s.paste(f"sqlite://{Path(directory) / 'switched.db'}")
            s.send(b"\r")
            s.wait_for("Connected to sqlite://", timeout=20)
            switched = tomllib.loads(saved.read_text())["database_url"]
            assert "/switched.db?" in switched, switched
            assert (Path(directory) / "switched.db").exists()
            s.send(b"\x11")
            s.wait_exit()
        # Hash checks also apply to the new storage backend.
        (skill / "helper.txt").unlink()
        with sqlite3.connect(archive) as db:
            db.execute("UPDATE agentsync_resources SET content_sha256=? WHERE path='skills/sample/helper.txt'", ("0" * 64,))
        failed = subprocess.run([BINARY, "sync-all"], env=env, cwd=project, text=True, capture_output=True)
        assert failed.returncode != 0 and "integrity check" in failed.stderr
        assert not (skill / "helper.txt").exists()


class Devices:
    """Two isolated devices that share one archive and a clone of the same repository."""

    def __init__(self, root):
        self.root = Path(root).resolve()
        self.archive = self.root / "archive.db"
        self.clones = {}
        for device in ("one", "two"):
            clone = self.root / device / "code/app"
            clone.mkdir(parents=True)
            self.git(clone, "init", "--quiet")
            self.git(clone, "remote", "add", "origin", "https://example.com/team/app.git")
            self.clones[device] = clone
            self.home(device).mkdir()

    @staticmethod
    def git(clone, *args):
        subprocess.run(["git", "-C", clone, "-c", "user.name=t", "-c", "user.email=t@example.com", *args], check=True)

    def home(self, device):
        return self.root / device / "claude"

    def folder(self, device, directory=None):
        """Where sessions started in a directory, by default the clone, are stored."""
        encoded = re.sub("[^a-zA-Z0-9]", "-", str(directory or self.clones[device]))
        return self.home(device) / "projects" / encoded

    def run(self, device, *args, check=True, cwd=None):
        env = {**os.environ, "CLAUDE_CONFIG_DIR": str(self.home(device)), "XDG_CONFIG_HOME": str(self.root / device / "config"), "AGENTSYNC_DATABASE_URL": f"sqlite://{self.archive}"}
        result = subprocess.run([BINARY, *args], env=env, cwd=cwd or self.clones[device], text=True, capture_output=True)
        assert not check or result.returncode == 0, result.stderr
        return result.stdout if check else result

    def sync(self, device):
        return self.run(device, "sync-all")

    def sql(self, query, *values):
        with sqlite3.connect(self.archive) as db:
            return db.execute(query, values).fetchall()


def write(path, text, age=0):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    stamp = time.time() - age
    os.utime(path, (stamp, stamp))


def shared_files():
    with tempfile.TemporaryDirectory(prefix="agentsync-shared-") as directory:
        devices = Devices(directory)
        one, two = devices.home("one"), devices.home("two")
        prompt = lambda stamp, text: json.dumps({"display": text, "timestamp": stamp, "project": "/x"}) + "\n"

        # Prompts typed on both devices survive, whichever file is newer.
        write(one / "history.jsonl", prompt(1, "shared") + prompt(3, "from one"), age=50)
        write(two / "history.jsonl", prompt(1, "shared") + prompt(2, "from two"), age=10)
        for device in ("one", "two", "one"):
            devices.sync(device)
        merged = prompt(1, "shared") + prompt(2, "from two") + prompt(3, "from one")
        assert (one / "history.jsonl").read_text() == merged
        assert (two / "history.jsonl").read_text() == merged
        assert "Uploaded: 0 | Downloaded: 0" in devices.sync("two")

        # Git moves tracked files; sync moves only the others.
        for device, text in (("one", "main"), ("two", "other branch")):
            clone = devices.clones[device]
            write(clone / "AGENTS.md", f"tracked on {text}\n")
            devices.git(clone, "add", "AGENTS.md")
            devices.git(clone, "commit", "--quiet", "-m", "rules")
        write(devices.clones["one"] / "docs/AGENTS.md", "local notes\n")
        devices.sync("one")
        devices.sync("two")
        assert (devices.clones["two"] / "AGENTS.md").read_text() == "tracked on other branch\n"
        assert (devices.clones["two"] / "docs/AGENTS.md").read_text() == "local notes\n"
        assert devices.sql("SELECT path FROM agentsync_resources WHERE kind='instructions'") == [("docs/AGENTS.md",)]

        # Trash uploaded by an earlier version is dropped instead of failing the sync.
        write(one / "skills/.trash/removed/old/SKILL.md", "old")
        write(one / "skills/kept/SKILL.md", "kept")
        devices.sync("one")
        columns = "agent,kind,scope,project_key,content,content_sha256,visibility,author_email,source_modified_at,created_at,updated_at"
        devices.sql(f"INSERT INTO agentsync_resources(resource_key,path,{columns}) SELECT 'trash','skills/.trash/removed/old/SKILL.md',{columns} FROM agentsync_resources WHERE path='skills/kept/SKILL.md'")
        devices.sync("two")
        assert devices.sql("SELECT path FROM agentsync_resources WHERE kind='skills'") == [("skills/kept/SKILL.md",)]
        assert not (two / "skills/.trash").exists() and (two / "skills/kept/SKILL.md").is_file()

        # Codex data left by an earlier version goes only on request.
        devices.sql(f"INSERT INTO agentsync_resources(resource_key,path,{columns}) SELECT 'codex','codex/sessions/a.jsonl','codex','histories',scope,project_key,content,content_sha256,visibility,author_email,source_modified_at,created_at,updated_at FROM agentsync_resources WHERE path='skills/kept/SKILL.md'")
        refused = devices.run("two", "remove-codex-data", check=False)
        assert refused.returncode != 0 and "histories: 1" in refused.stdout and "--yes" in refused.stderr, refused
        assert "Deleted 1 files" in devices.run("two", "remove-codex-data", "--yes")
        assert "no Codex data" in devices.run("two", "remove-codex-data")

        # The outcome of the last sync is kept for the worker and the status bar.
        status = json.loads((devices.root / "two/config/agentsync/sync-status.json").read_text())
        assert abs(status["synced_at"] - time.time()) < 60 and status["error"] is None, status


def resume_and_expiry():
    """Sessions stuck in another device's folder move to the clone; idle ones expire everywhere."""
    with tempfile.TemporaryDirectory(prefix="agentsync-resume-") as directory:
        root = Path(directory).resolve()
        encode = lambda path: re.sub("[^a-zA-Z0-9]", "-", str(path))
        stuck, idle = "0b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a21", "1b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a22"
        base = {**os.environ, "AGENTSYNC_DATABASE_URL": f"sqlite://{root / 'archive.db'}"}

        def clone(path, name):
            path.mkdir(parents=True)
            subprocess.run(["git", "init", "--quiet", path], check=True)
            subprocess.run(["git", "-C", path, "remote", "add", "origin", f"https://example.com/team/{name}.git"], check=True)
            return path

        def sync(device, cwd):
            env = {**base, "CLAUDE_CONFIG_DIR": str(root / device / "claude"), "XDG_CONFIG_HOME": str(root / device / "config")}
            return subprocess.check_output([BINARY, "sync-all"], env=env, cwd=cwd, text=True)

        def write(device, folder, session, cwd, age_days=0):
            path = root / device / "claude/projects" / encode(folder) / f"{session}.jsonl"
            companion = path.with_suffix("") / "tool-results/out.txt"
            companion.parent.mkdir(parents=True)
            path.write_text(json.dumps({"type": "user", "sessionId": session, "cwd": str(cwd), "message": {"content": "hi"}}) + "\n")
            companion.write_text("output\n")
            stamp = time.time() - age_days * 86400
            for file in (path, companion):
                os.utime(file, (stamp, stamp))
            return path

        app = clone(root / "one/Work/app", "app")
        write("one", app, stuck, app)
        assert "Expired" not in sync("one", app)
        # The other device cloned the project elsewhere, never ran Claude in it, and an
        # earlier version already restored the session into the first device's folder.
        here = clone(root / "two/Projects/app", "app")
        other = clone(root / "two/Projects/other", "other")
        old_copy = write("two", app, stuck, app)
        app.rename(root / "one/Work/moved")
        output = sync("two", other)
        assert "Relocated: 1" in output, output
        restored = root / "two/claude/projects" / encode(here) / f"{stuck}.jsonl"
        assert restored.is_file() and (restored.with_suffix("") / "tool-results/out.txt").is_file()
        assert not old_copy.exists()
        output = sync("two", other)
        assert "Uploaded: 0 | Downloaded: 0" in output and "Relocated" not in output, output

        # Idle for 31 days: removed here and in the archive, and not uploaded again.
        expired = write("two", other, idle, other, age_days=31)
        with sqlite3.connect(root / "archive.db") as db:
            db.execute("UPDATE agentsync_resources SET source_modified_at=? WHERE path LIKE ?",
                       (int((time.time() - 31 * 86400) * 1_000_000), f"%{stuck}%"))
        output = sync("two", other)
        assert "Expired: 1" in output, output
        assert not expired.exists() and not expired.with_suffix("").exists()
        assert restored.is_file(), "a session used recently on this device must stay"
        with sqlite3.connect(root / "archive.db") as db:
            assert db.execute("SELECT count(*) FROM agentsync_resources WHERE path LIKE ?", (f"%{idle}%",)).fetchone()[0] == 0
            assert db.execute("SELECT count(*) FROM agentsync_removed_resources WHERE name=?", (idle,)).fetchone()[0] == 1
        assert "Expired" not in sync("two", other)


def cross_device():
    with tempfile.TemporaryDirectory(prefix="agentsync-cross-device-") as directory:
        root = Path(directory)
        source = root / "source"
        claude, project, _, fixture_session = fixture(source)
        git_config = '[remote "origin"]\nurl = https://example.com/team/shared.git\n'
        subprocess.run(["git", "init", "--quiet", project], check=True)
        (project / ".git/config").write_text(git_config)
        claude_skill = claude / "skills/claude-skill/SKILL.md"
        claude_skill.parent.mkdir(parents=True)
        claude_skill.write_text("# Claude skill")
        scoped_skill = project / ".claude/skills/scoped/SKILL.md"
        scoped_skill.parent.mkdir(parents=True)
        scoped_skill.write_text("# Claude project skill")
        session_id = "0b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a21"
        claude_session = claude / f"projects/original-checkout/{session_id}.jsonl"
        claude_session.parent.mkdir(parents=True)
        companions = {
            f"{session_id}/tool-results/output.txt": "large tool output\n",
            f"{session_id}/subagents/agent-1.jsonl": json.dumps({"type": "user", "isSidechain": True}) + "\n",
        }
        for relative, text in companions.items():
            (claude_session.parent / relative).parent.mkdir(parents=True, exist_ok=True)
            (claude_session.parent / relative).write_text(text)
        (claude_session.parent / "memory").mkdir()
        (claude_session.parent / "memory/MEMORY.md").write_text("not a session\n")
        messages = [
            {"type": "user", "sessionId": session_id, "cwd": str(project),
             "timestamp": "2026-01-01T00:01:00Z", "message": {"content": "Claude fixture conversation"}},
            {"type": "assistant", "sessionId": session_id, "cwd": str(project),
             "timestamp": "2026-01-01T00:01:03Z",
             "message": {"content": [{"type": "thinking", "thinking": "hidden"},
                                     {"type": "text", "text": "Claude fixture answer"}]}},
        ]
        claude_session.write_text("".join(json.dumps(row) + "\n" for row in messages))
        agents = {claude / "CLAUDE.md": "# Global rules\n", project / "AGENTS.md": "# Project rules\n",
                  project / "docs/AGENTS.md": "# Docs rules\n", project / "node_modules/pkg/AGENTS.md": "ignored\n"}
        for path, text in agents.items():
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        archive = root / "archive.db"
        url = f"sqlite://{archive}"
        env = {**os.environ, "CLAUDE_CONFIG_DIR": str(claude), "XDG_CONFIG_HOME": str(source / "config"), "AGENTSYNC_DATABASE_URL": url}

        def command(*args, cwd=project, command_env=env):
            return subprocess.check_output([BINARY, *args], env=command_env, cwd=cwd, text=True)

        # 3 global and 2 project skill files; 4 transcript files in each of the global and project
        # scopes; the global CLAUDE.md and 2 project AGENTS.md files.
        assert "Uploaded: 16" in command("sync-all")
        assert "Uploaded: 0 | Downloaded: 0" in command("sync-all")
        scoped_skill.write_text("# Edited in Claude")
        stamp = time.time() + 10
        os.utime(scoped_skill, (stamp, stamp))
        assert "Uploaded: 1" in command("sync-all")
        with sqlite3.connect(archive) as db:
            assert {agent for (agent,) in db.execute("SELECT DISTINCT agent FROM agentsync_resources WHERE kind='histories'")} == {"claude"}
            histories = db.execute("SELECT path, visibility FROM agentsync_resources WHERE kind='histories'").fetchall()
            assert histories.count((f"claude/projects/original-checkout/{session_id}.jsonl", "private")) == 2
            for relative in companions:
                assert histories.count((f"claude/projects/original-checkout/{relative}", "private")) == 2
            assert not any("memory" in path for path, _ in histories)
            instructions = db.execute("SELECT agent, scope, path, visibility FROM agentsync_resources WHERE kind='instructions' ORDER BY scope, path").fetchall()
            assert instructions == [("claude", "global", "CLAUDE.md", "private"), ("claude", "project", "AGENTS.md", "private"),
                                    ("claude", "project", "docs/AGENTS.md", "private")], instructions
            assert db.execute("SELECT path FROM agentsync_resources WHERE path LIKE '%/scoped/SKILL.md'").fetchall() == [
                (".claude/skills/scoped/SKILL.md",),
            ]

        # The first sync filed the session under the checkout it was recorded in.
        claude_session = fixture_session.parent / claude_session.name
        project.rename(source / "old-checkout")
        destination = root / "destination"
        checkout = destination / "renamed-checkout"
        (checkout / ".git").mkdir(parents=True)
        subprocess.run(["git", "init", "--quiet", checkout], check=True)
        (checkout / ".git/config").write_text(git_config)
        dest_claude = destination / "claude"
        dest_claude.mkdir()
        dest_env = {**env, "CLAUDE_CONFIG_DIR": str(dest_claude), "AGENTSYNC_BACKGROUND": "on", "AGENTSYNC_CLIPBOARD": "internal"}

        with TuiSession(BINARY, env=dest_env, cwd=checkout) as session:
            worker_env = {**dest_env, "XDG_CONFIG_HOME": str(session.config_dir)}
            session.wait_for("0 items")
            session.send(b"\x13")
            session.wait_for("Uploaded: 0", timeout=20)
            # Claude Code resumes by working directory, so restore into this checkout's folder.
            local_folder = dest_claude / "projects" / re.sub("[^a-zA-Z0-9]", "-", str(checkout.resolve()))
            assert (local_folder / claude_session.name).read_bytes() == claude_session.read_bytes()
            assert (local_folder / fixture_session.name).read_bytes() == fixture_session.read_bytes()
            for relative, text in companions.items():
                assert (local_folder / relative).read_text() == text
            assert not (dest_claude / "projects/original-checkout").exists()
            assert (checkout / ".claude/skills/scoped/SKILL.md").read_text() == "# Edited in Claude"
            assert (dest_claude / "skills/claude-skill/SKILL.md").read_text() == "# Claude skill"
            assert (dest_claude / "CLAUDE.md").read_text() == "# Global rules\n"
            assert (checkout / "AGENTS.md").read_text() == "# Project rules\n"
            assert (checkout / "docs/AGENTS.md").read_text() == "# Docs rules\n"
            assert not (checkout / "node_modules").exists()
            # Alt+2 lists the instruction files; their content opens in the reader.
            session.send(b"\x1b2")
            session.wait_for("Local instructions")
            session.wait_for("Global [global] sqlite@local (private")
            session.click_text("renamed-checkout [project]", within=(0, 1, 48, 17))
            session.wait_for("docs/")
            session.send(b"\x1b[B\x1b[B")
            session.wait_for("# Project rules")
            session.wait_for("File: AGENTS.md")
            session.send(b"\x1b5")
            session.wait_for("renamed-checkout")
            session.wait_for("2 sessions [private] renamed-checkout")
            session.wait_absent("Remote projects · refreshing", timeout=20)
            session.click_text("2 sessions [private] sample-project", within=(60, 1, 60, 33))
            session.send(b"\x1b[19~")
            session.wait_for("2 sessions [public] renamed-checkout")
            session.wait_for("2 sessions [public] sample-project")
            session.click_text("2 sessions [public] renamed-checkout", within=(0, 1, 60, 33))
            session.send(b"\x1b[19~")
            session.wait_for("2 sessions [private] sample-project")
            assert "Claude fixture conversation" not in session.screen.text
            # Keep the worker waiting at the sync lock while navigating the cached views.
            with (session.config_dir / "agentsync/sync.lock").open("rb") as sync_lock:
                fcntl.flock(sync_lock, fcntl.LOCK_EX)
                session.send(b"\x13")
                session.wait_for("Esc Cancel")
                session.send(b"\x1b1")
                session.wait_for("Remote skills")
                session.click_text("Esc Cancel")
                session.wait_for("Sync cancelled")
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


def documents():
    """Instructions and memory follow whichever device changed them, and nothing is lost."""
    with tempfile.TemporaryDirectory(prefix="agentsync-documents-") as directory:
        devices = Devices(directory)
        one, two = devices.home("one"), devices.home("two")
        memory = {device: devices.folder(device) / "memory" for device in devices.clones}
        copies = lambda path: [content.decode() for (content,) in devices.sql(
            "SELECT content FROM agentsync_file_versions WHERE path=? ORDER BY saved_at DESC", path)]

        # First sync of a device: the archive wins, its own copy is kept, and the index is merged.
        write(one / "CLAUDE.md", "rules of one\n", age=500)
        write(two / "CLAUDE.md", "rules of two\n", age=10)
        write(memory["one"] / "MEMORY.md", "# Memory\n- a\n- b\n", age=500)
        write(memory["one"] / "a.md", "a", age=500)
        write(memory["one"] / "b.md", "b", age=500)
        write(memory["one"] / ".lock", "ignored")
        write(memory["two"] / "MEMORY.md", "# Memory\n- z\n", age=10)
        write(memory["two"] / "z.md", "z", age=10)
        assert "Uploaded: 4" in devices.sync("one")
        output = devices.sync("two")
        assert "Old copies kept (F4): 1" in output, output
        assert (two / "CLAUDE.md").read_text() == "rules of one\n" and copies("CLAUDE.md") == ["rules of two\n"]
        assert (memory["two"] / "a.md").read_text() == "a"
        devices.sync("one")
        index = "# Memory\n- z\n- a\n- b\n"
        assert (memory["one"] / "MEMORY.md").read_text() == (memory["two"] / "MEMORY.md").read_text() == index
        assert (memory["one"] / "z.md").read_text() == "z"
        for device in devices.clones:
            output = devices.sync(device)
            assert "Uploaded: 0 | Downloaded: 0" in output and "kept" not in output, output
        assert {row for row in devices.sql("SELECT DISTINCT visibility FROM agentsync_resources WHERE kind='memory'")} == {("private",)}

        # A change on one side wins even with an older date.
        write(two / "CLAUDE.md", "changed on two\n", age=9000)
        assert "Uploaded: 1" in devices.sync("two")
        assert "Downloaded: 1" in devices.sync("one")
        assert (one / "CLAUDE.md").read_text() == "changed on two\n"
        # Changed on both: the newest wins and the other copy is kept.
        write(one / "CLAUDE.md", "edit on one\n", age=20)
        write(two / "CLAUDE.md", "edit on two\n", age=5)
        devices.sync("one")
        assert "Old copies kept (F4): 1" in devices.sync("two")
        devices.sync("one")
        assert (one / "CLAUDE.md").read_text() == (two / "CLAUDE.md").read_text() == "edit on two\n"
        assert copies("CLAUDE.md")[0] == "edit on one\n"

        # A deleted note disappears everywhere, unless another device edited it meanwhile.
        (memory["one"] / "a.md").unlink()
        (memory["one"] / "z.md").unlink()
        write(memory["one"] / "MEMORY.md", "# Memory\n- b\n")
        write(memory["two"] / "z.md", "z, edited")
        write(memory["two"] / "MEMORY.md", "# Memory\n- z\n- a\n- b\n- new\n")
        assert "Deleted: 2" in devices.sync("one")
        output = devices.sync("two")
        assert "Deleted: 1" in output, output
        assert not (memory["two"] / "a.md").exists() and copies("memory/a.md") == ["a"]
        devices.sync("one")
        assert (memory["one"] / "z.md").read_text() == "z, edited"
        assert (memory["one"] / "MEMORY.md").read_text() == (memory["two"] / "MEMORY.md").read_text() == "# Memory\n- b\n- new\n"
        assert "Uploaded: 0 | Downloaded: 0" in devices.sync("two")

        # Losing the whole folder is an accident; deleting instructions is not synced either.
        shutil.rmtree(memory["two"])
        (two / "CLAUDE.md").unlink()
        output = devices.sync("two")
        assert "Downloaded: 4" in output and "Deleted" not in output, output
        assert sorted(path.name for path in memory["two"].iterdir()) == ["MEMORY.md", "b.md", "z.md"]

        # A worktree shares the memory of its main checkout and gets no folder of its own.
        clone = devices.clones["one"]
        devices.git(clone, "commit", "--quiet", "--allow-empty", "-m", "start")
        worktree = devices.root / "one/code/app-feature"
        devices.git(clone, "worktree", "add", "--quiet", worktree)
        write(memory["one"] / "b.md", "b, from a worktree")
        assert "Uploaded: 1" in devices.run("one", "sync-all", cwd=worktree)
        assert not devices.folder("one", worktree).exists()

        # A custom memory location is the user's own arrangement.
        write(two / "settings.json", json.dumps({"autoMemoryDirectory": "/elsewhere"}))
        devices.sync("two")
        assert (memory["two"] / "b.md").read_text() == "b"


def new_device():
    """One sync is enough on a device that learns its projects from the sessions it receives."""
    with tempfile.TemporaryDirectory(prefix="agentsync-new-device-") as directory:
        devices = Devices(directory)
        one, two = devices.home("one"), devices.home("two")
        # Both devices keep the clone at the same path.
        clone, session = devices.clones["one"], "0b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a21"
        write(devices.folder("one") / f"{session}.jsonl", json.dumps({"type": "user", "sessionId": session, "cwd": str(clone), "message": {"content": "hi"}}) + "\n")
        write(devices.folder("one") / "memory/note.md", "note")
        write(one / "CLAUDE.md", "rules")
        devices.sync("one")
        elsewhere = devices.root / "two/empty"
        elsewhere.mkdir()
        output = devices.run("two", "sync-all", cwd=elsewhere)
        assert "Uploaded: 0 | Downloaded: 3" in output, output
        folder = devices.folder("two", clone)
        assert (folder / f"{session}.jsonl").is_file() and (folder / "memory/note.md").read_text() == "note"
        assert (two / "CLAUDE.md").read_text() == "rules"
        assert "Uploaded: 0 | Downloaded: 0" in devices.run("two", "sync-all", cwd=elsewhere)


def restore_and_exclude():
    """F4 brings an old copy back on every device; F9 keeps a project off the archive."""
    with tempfile.TemporaryDirectory(prefix="agentsync-restore-") as directory:
        devices = Devices(directory)
        one, two = devices.home("one"), devices.home("two")
        session = "0b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a21"
        line = lambda text, **fields: json.dumps({"type": "user", "sessionId": session, "cwd": str(devices.clones["one"]), "message": {"content": text}, **fields}) + "\n"
        transcript = {device: devices.folder(device) / f"{session}.jsonl" for device in devices.clones}
        kept = lambda kind: [content.decode() for (content,) in devices.sql("SELECT content FROM agentsync_file_versions WHERE kind=? ORDER BY saved_at DESC", kind)]

        # A session that only grew needs no old copy. Two different endings keep the losing one.
        write(transcript["one"], line("start"), age=300)
        write(one / "CLAUDE.md", "first\n", age=300)
        for device in ("one", "two"):
            devices.sync(device)
        write(transcript["one"], line("start") + line("more"), age=200)
        for device in ("one", "two"):
            devices.sync(device)
        assert kept("histories") == []
        write(transcript["one"], line("start") + line("more") + line("end on one"), age=100)
        write(transcript["two"], line("start") + line("more") + line("end on two"), age=50)
        devices.sync("one")
        assert "Old copies kept (F4): 1" in devices.sync("two")
        assert kept("histories") == [line("start") + line("more") + line("end on one")]
        write(one / "CLAUDE.md", "second\n")
        devices.sync("one")
        devices.sync("two")

        env = {"CLAUDE_CONFIG_DIR": str(one), "AGENTSYNC_DATABASE_URL": f"sqlite://{devices.archive}", "AGENTSYNC_CLIPBOARD": "internal"}
        with TuiSession(BINARY, env=env, cwd=devices.clones["one"], config_dir=devices.root / "one/config") as tui:
            tui.send(b"\x1b2")
            tui.wait_for("Global [global]")
            tui.send(b"\x1bOS")
            tui.wait_for("Old copies of Global")
            tui.wait_for("Start of this copy")
            tui.wait_for("first")
            tui.send(b"\r")
            tui.wait_for("Restored CLAUDE.md.", timeout=20)
            assert (one / "CLAUDE.md").read_text() == "first\n" and kept("instructions")[0] == "second\n"
            tui.send(b"\x1b5")
            tui.wait_for("1 session [private] app")
            tui.wait_absent("refreshing", timeout=20)
            tui.send(b"\x1bOS")
            tui.wait_for("Old copies of sessions of app")
            tui.send(b"\r")
            tui.wait_for(f"Restored claude/projects/", timeout=20)
            assert transcript["one"].read_text() == line("start") + line("more") + line("end on one")
            tui.wait_absent("refreshing", timeout=20)
            tui.send(b"\x1b[20~")
            tui.wait_for("1 session [never syncs] app", timeout=20)
            tui.send(b"\x11")
            tui.wait_exit()
        devices.sync("two")
        assert (two / "CLAUDE.md").read_text() == "first\n"
        assert "end on two" in transcript["two"].read_text(), "an excluded project must not change on any device"

        # Nothing new of the excluded project leaves either device; other work still syncs.
        def archived():
            return devices.sql("SELECT kind,scope,path,content_sha256 FROM agentsync_resources WHERE path<>'claude/history.jsonl' ORDER BY 1,2,3")
        before = archived()
        gone = devices.root / "one/code/app-gone"
        devices.git(devices.clones["one"], "commit", "--quiet", "--allow-empty", "-m", "start")
        devices.git(devices.clones["one"], "worktree", "add", "--quiet", gone)
        devices.run("one", "sync-all", cwd=gone)
        devices.git(devices.clones["one"], "worktree", "remove", gone)
        other, fresh = "1b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a22", "2b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a23"
        write(devices.folder("one", gone) / f"{other}.jsonl", line("secret in a removed worktree", sessionId=other, cwd=str(gone)))
        write(transcript["one"], line("secret"))
        write(devices.folder("one") / "memory/secret.md", "secret")
        write(devices.clones["one"] / "CLAUDE.local.md", "secret")
        write(devices.clones["one"] / ".claude/skills/secret/SKILL.md", "secret")
        plain = devices.root / "one/plain"
        plain.mkdir()
        write(devices.folder("one", plain) / f"{fresh}.jsonl", line("fine", sessionId=fresh, cwd=str(plain)))
        prompt = lambda text, project: json.dumps({"display": text, "timestamp": 1, "project": str(project)}) + "\n"
        history = prompt("secret", devices.clones["one"]) + prompt("secret", gone) + prompt("fine", plain)
        write(one / "history.jsonl", history)
        for device in ("one", "two", "one"):
            devices.sync(device)
        added = [row for row in archived() if row not in before]
        assert added and all(fresh in path for _, _, path, _ in added), added
        assert devices.sql("SELECT content FROM agentsync_resources WHERE path='claude/history.jsonl'") == [(prompt("fine", plain).encode(),)]
        assert (one / "history.jsonl").read_text() == history
        assert (two / "history.jsonl").read_text() == prompt("fine", plain)
        assert not any(b"secret" in content for (content,) in devices.sql("SELECT content FROM agentsync_resources UNION ALL SELECT content FROM agentsync_file_versions"))
        assert "Uploaded: 0 | Downloaded: 0" in devices.sync("one")

        # Lifting the exclusion syncs everything that waited.
        devices.sql("DELETE FROM agentsync_excluded_projects")
        devices.sync("one")
        devices.sync("two")
        assert (devices.folder("two") / "memory/secret.md").read_text() == "secret"
        assert (two / "history.jsonl").read_text().count("secret") == 2


def configuration():
    """Portable settings and personal files sync; everything else in the home stays local."""
    with tempfile.TemporaryDirectory(prefix="agentsync-configuration-") as directory:
        devices = Devices(directory)
        one, two = devices.home("one"), devices.home("two")
        settings = lambda home: json.loads((home / "settings.json").read_text())
        archived = lambda: json.loads(devices.sql("SELECT content FROM agentsync_resources WHERE path='settings.json'")[0][0])
        first = {"env": {"TOKEN": "private-value"}, "theme": "dark", "permissions": {"allow": ["private-value"]},
                 "hooks": {"Stop": ["private-value"]}, "enabledPlugins": {"tool@market": True}}
        second = {"model": "opus", "env": {"HOME_TWO": "private-value"}, "theme": "light"}
        write(one / "settings.json", json.dumps(first), age=500)
        write(two / "settings.json", json.dumps(second), age=10)
        write(one / "agents/reviewer.md", "agent")
        write(one / "commands/team/ship.md", "command")
        write(one / "keybindings.json", "{}")
        write(one / "settings.local.json", "private-value")
        write(one / ".credentials.json", "private-value")
        write(one / ".claude.json", "private-value")
        write(one / "plugins/installed_plugins.json", json.dumps({"plugins": {"tool@market": [{}]}}))
        devices.sync("one")
        assert settings(one) == first and archived() == {"enabledPlugins": {"tool@market": True}, "theme": "dark"}
        assert "Old copies kept (F4): 1" in devices.sync("two")
        assert settings(two) == {"env": second["env"], **archived()}
        assert (two / "agents/reviewer.md").read_text() == "agent" and (two / "commands/team/ship.md").is_file()
        assert not (two / "plugins").exists() and not (two / ".credentials.json").exists()

        # Local settings never cause an upload; portable ones reach the other device.
        write(two / "settings.json", json.dumps({**settings(two), "env": {}, "theme": "dark"}))
        assert "Uploaded: 0 | Downloaded: 0" in devices.sync("two")
        write(two / "settings.json", json.dumps({**settings(two), "theme": "light"}))
        assert "Uploaded: 1" in devices.sync("two")
        assert "Downloaded: 1" in devices.sync("one")
        assert settings(one) == {**first, "theme": "light"}
        assert "Uploaded: 0 | Downloaded: 0" in devices.sync("one")

        # An archive someone tampered with cannot add hooks.
        planted = json.dumps({"hooks": {"Stop": []}, "theme": "planted"}).encode()
        devices.sql("UPDATE agentsync_resources SET content=?, content_sha256=? WHERE path='settings.json'", planted, hashlib.sha256(planted).hexdigest())
        devices.sync("one")
        assert settings(one) == {key: value for key, value in {**first, "theme": "planted"}.items() if key != "enabledPlugins"}
        devices.sync("one")
        assert archived() == {"theme": "planted"}

        # Broken settings and linked files are left alone without failing the sync.
        write(two / "settings.json", "{ broken")
        (two / "agents/reviewer.md").unlink()
        (two / "agents/reviewer.md").symlink_to(devices.root / "elsewhere.md")
        write(devices.root / "dotfiles.md", "linked")
        write(one / "CLAUDE.md", "rules")
        (two / "CLAUDE.md").symlink_to(devices.root / "dotfiles.md")
        for device in ("one", "two"):
            devices.sync(device)
        assert (two / "settings.json").read_text() == "{ broken"
        assert (two / "CLAUDE.md").is_symlink() and (devices.root / "dotfiles.md").read_text() == "linked"
        assert not any(b"private-value" in content for (content,) in devices.sql("SELECT content FROM agentsync_resources UNION ALL SELECT content FROM agentsync_file_versions"))

        write(two / "settings.json", json.dumps({"enabledPlugins": {"tool@market": True}}))
        env = {"CLAUDE_CONFIG_DIR": str(two), "AGENTSYNC_DATABASE_URL": f"sqlite://{devices.archive}", "AGENTSYNC_CLIPBOARD": "internal"}
        with TuiSession(BINARY, env=env, cwd=devices.clones["two"], config_dir=devices.root / "two/config") as tui:
            tui.send(b"\x1b4")
            tui.wait_for("Local config")
            tui.wait_for("claude plugin install tool@market")
            tui.wait_for("Add these marketplaces first: market")
            tui.send(b"\x11")
            tui.wait_exit()


def main():
    for part in (single_device, cross_device, resume_and_expiry, shared_files, documents, new_device, restore_and_exclude, configuration):
        part()
    print("SQLite smoke passed: sync, archive integrity, cross-device Claude restore, resume repair, expiry, detached worker, prompt history merge, Git-tracked files, archived trash, instructions, memory, old copies, excluded projects, configuration")


if __name__ == "__main__":
    main()
