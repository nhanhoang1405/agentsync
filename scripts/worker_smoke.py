"""The background worker catches up on overdue syncs and leaves recent ones alone."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from fixtures import fixture

BINARY = Path(os.environ.get("AGENTSYNC_BINARY", "target/debug/agentsync")).resolve()


def main():
    with tempfile.TemporaryDirectory(prefix="agentsync-worker-") as directory:
        root = Path(directory)
        home, project, skill, _ = fixture(root)
        status = root / "config/agentsync/sync-status.json"
        env = {**os.environ, "CLAUDE_CONFIG_DIR": str(home), "CODEX_HOME": str(root / "codex"), "XDG_CONFIG_HOME": str(root / "config"),
               "AGENTSYNC_DATABASE_URL": f"sqlite://{root / 'archive.db'}"}

        def command(name):
            return subprocess.check_output([BINARY, name], env=env, cwd=project, text=True)

        def saved():
            return json.loads(status.read_text())

        def wait(condition, message, timeout=10):
            deadline = time.monotonic() + timeout
            while not condition():
                assert time.monotonic() < deadline, message
                time.sleep(0.05)

        def worker():
            return subprocess.Popen([BINARY, "background"], env=env, cwd=project, text=True,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

        # Never synced: due at once.
        process = worker()
        wait(status.exists, "a new worker must sync immediately")
        first = saved()["synced_at"]
        command("stop-background")
        output = process.communicate(timeout=10)[0]
        assert "Uploaded: 5" in output, output

        # Synced recently: a restarted worker waits instead of syncing again.
        process = worker()
        time.sleep(1.5)
        command("stop-background")
        assert process.communicate(timeout=10)[0] == ""
        assert saved()["synced_at"] == first

        # Overdue after sleep or a reboot: syncs as soon as it starts.
        status.write_text(json.dumps({**saved(), "synced_at": first - 6 * 3600}))
        (skill / "new.txt").write_text("written while the worker was off\n")
        process = worker()
        wait(lambda: saved()["synced_at"] >= first, "an overdue worker must sync immediately")
        command("stop-background")
        assert "Uploaded: 1" in process.communicate(timeout=10)[0]

        # A failure is recorded with its reason and keeps the last success.
        env["AGENTSYNC_DATABASE_URL"] = f"sqlite://{root / 'archive.db'}?mode=rw"
        command("sync-all")
        (root / "archive.db").rename(root / "moved.db")
        assert subprocess.run([BINARY, "sync-all"], env=env, cwd=project, capture_output=True).returncode != 0
        failed = saved()
        assert failed["failed_at"] and failed["error"] and failed["synced_at"], failed
    print("Worker smoke passed: first sync, restart, overdue catch-up, recorded failure")


if __name__ == "__main__":
    main()
