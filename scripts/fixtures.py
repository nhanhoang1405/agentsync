"""Small isolated Claude Code fixture shared by the terminal and sync smoke tests."""
import json
from pathlib import Path
import re

SESSION_ID = "6f1c2b8e-3d4a-4b5c-8e9f-0a1b2c3d4e5f"


def fixture(root):
    root = Path(root)
    home = root / "claude"
    project = root / "sample-project"
    project.mkdir(parents=True)
    (project / ".git").mkdir()  # Keep root detection inside the isolated fixture.
    skill = home / "skills" / "sample"
    skill.mkdir(parents=True)
    (skill / "SKILL.md").write_text("# Fixture skill\nhello 世界\nplain **text**\n")
    (skill / "helper.txt").write_text("helper payload\n")
    project_skill = project / ".claude" / "skills" / "project-skill"
    project_skill.mkdir(parents=True)
    (project_skill / "SKILL.md").write_text("# Project skill\nproject payload\n")
    folder = re.sub("[^a-zA-Z0-9]", "-", str(project.resolve()))
    session = home / "projects" / folder / f"{SESSION_ID}.jsonl"
    session.parent.mkdir(parents=True)
    common = {"sessionId": SESSION_ID, "cwd": str(project)}
    rows = [
        {**common, "type": "user", "timestamp": "2026-01-01T00:00:01Z",
         "message": {"role": "user", "content": "Fixture conversation"}},
        {**common, "type": "assistant", "timestamp": "2026-01-01T00:00:02Z",
         "message": {"role": "assistant", "content": [{"type": "text", "text": "Plain answer **without rendering**"}]}},
    ]
    session.write_text("".join(json.dumps(row) + "\n" for row in rows))
    return home, project, skill, session
