//! Projects that must never sync, and the sessions and prompts they own.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::Result;
use serde_json::Value;

use crate::{
    agent::{project_directory_name, session_cwd},
    db::SessionFile,
    model::{Scope, session_id},
    project::canonicalize,
    sessions::LocalSession,
};

/// Sessions and prompts lie in shared places, so each one is matched to its
/// project by its working directory. With nothing excluded, nothing is hidden.
#[derive(Debug, Default)]
pub(crate) struct Excluded {
    keys: BTreeMap<String, String>,
    /// Known checkouts, including deleted ones, and whether each is excluded.
    checkouts: Vec<(PathBuf, bool)>,
    sessions: HashSet<String>,
    places: RefCell<HashMap<PathBuf, bool>>,
}

impl Excluded {
    /// `indexed` lists the sessions this device already matched to a project.
    pub fn new<'a>(
        keys: BTreeMap<String, String>,
        checkouts: impl IntoIterator<Item = (&'a Path, &'a str)>,
        archived: &[SessionFile],
        local: &[LocalSession],
        indexed: impl Fn(&str) -> Result<Vec<String>>,
    ) -> Result<Self> {
        if keys.is_empty() {
            return Ok(Self::default());
        }
        let checkouts: Vec<_> = checkouts
            .into_iter()
            .map(|(root, key)| (root.to_owned(), keys.contains_key(key)))
            .collect();
        let mut sessions = HashSet::new();
        for key in keys.keys() {
            sessions.extend(indexed(key)?);
        }
        let mut shared = HashSet::new();
        for file in archived {
            let Some(id) = session_id(&file.path) else {
                continue;
            };
            if file.scope == Scope::Project && keys.contains_key(&file.project_key) {
                sessions.insert(id.to_owned());
            }
            shared.insert(id);
        }
        let folders: HashSet<_> = checkouts
            .iter()
            .filter(|(_, excluded)| *excluded)
            .map(|(root, _)| project_directory_name(root))
            .collect();
        let mut found = Self {
            keys,
            checkouts,
            ..Self::default()
        };
        for session in local {
            let hidden = session
                .folder()
                .is_some_and(|folder| folders.contains(folder))
                || session_cwd(&session.transcript()).is_some_and(|cwd| {
                    found.owner(&cwd).unwrap_or_else(|| {
                        // An archived session was matched when it was uploaded.
                        !shared.contains(session.id.as_str()) && !cwd.exists()
                    })
                });
            if hidden {
                sessions.insert(session.id.clone());
            }
        }
        found.sessions = sessions;
        Ok(found)
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn project(&self, key: &str) -> bool {
        self.keys.contains_key(key)
    }

    pub fn session_id(&self, id: &str) -> bool {
        self.sessions.contains(id)
    }

    /// Whether an archive path belongs to a session that must not sync.
    pub fn session(&self, path: &str) -> bool {
        session_id(path).is_some_and(|id| self.session_id(id))
    }

    /// Whether the innermost known checkout around `directory` is excluded.
    fn owner(&self, directory: &Path) -> Option<bool> {
        let directory = canonicalize(directory).unwrap_or_else(|_| directory.to_owned());
        self.checkouts
            .iter()
            .filter(|(root, _)| directory.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .map(|(_, excluded)| *excluded)
    }

    /// Whether prompts typed in `directory` stay on this device. A directory
    /// that is gone and unknown may have been a checkout of an excluded project.
    fn place(&self, directory: &Path) -> bool {
        if let Some(hidden) = self.places.borrow().get(directory) {
            return *hidden;
        }
        let hidden = self.owner(directory).unwrap_or_else(|| !directory.exists());
        self.places.borrow_mut().insert(directory.into(), hidden);
        hidden
    }

    /// The prompt history without the prompts that must not sync.
    pub fn shared_prompts(&self, history: &[u8]) -> Vec<u8> {
        if self.is_empty() {
            return history.to_vec();
        }
        history
            .split_inclusive(|byte| *byte == b'\n')
            .filter(|line| {
                let Ok(entry) = serde_json::from_slice::<Value>(line) else {
                    return false;
                };
                let field = |name| entry.get(name).and_then(Value::as_str);
                !field("sessionId").is_some_and(|id| self.sessions.contains(id))
                    && !field("project").is_some_and(|project| self.place(Path::new(project)))
            })
            .flatten()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::SystemTime};

    fn excluded(root: &Path, local: &[LocalSession]) -> Excluded {
        let archived =
            [("secret", "old-secret"), ("open", "known-open")].map(|(key, id)| SessionFile {
                scope: Scope::Project,
                project_key: key.into(),
                path: format!("claude/projects/-x/{id}.jsonl"),
                active_at: SystemTime::now(),
            });
        let gone = root.join("gone-worktree");
        let (secret, nested, open) = (
            root.join("secret"),
            root.join("secret/vendor/open"),
            root.join("open"),
        );
        Excluded::new(
            BTreeMap::from([("secret".to_owned(), "Secret".to_owned())]),
            [
                (secret.as_path(), "secret"),
                (gone.as_path(), "secret"),
                (nested.as_path(), "open"),
                (open.as_path(), "open"),
            ],
            &archived,
            local,
            |key| Ok(vec![format!("indexed-{key}")]),
        )
        .unwrap()
    }

    #[test]
    fn sessions_and_prompts_follow_the_innermost_checkout() {
        let directory = tempfile::tempdir().unwrap();
        let root = canonicalize(directory.path()).unwrap();
        for path in ["secret/sub", "secret/vendor/open", "open", "plain"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let projects = root.join("projects");
        let session = |id: &str, folder: &str, cwd: &str| {
            let folder = projects.join(folder);
            fs::create_dir_all(&folder).unwrap();
            let line = serde_json::json!({"cwd": root.join(cwd)});
            fs::write(folder.join(format!("{id}.jsonl")), line.to_string()).unwrap();
            LocalSession::new(id, &folder)
        };
        let secret_folder = project_directory_name(&root.join("secret"));
        let local = [
            session("in-secret", "-a", "secret/sub"),
            session("in-worktree", "-b", "gone-worktree/sub"),
            session("moved-here", &secret_folder, "elsewhere/device"),
            session("in-nested", "-c", "secret/vendor/open"),
            session("in-open", "-d", "open"),
            session("in-plain", "-e", "plain"),
            session("unknown", "-f", "never/seen"),
            session("known-open", "-g", "other/device"),
        ];
        let excluded = excluded(&root, &local);
        let hidden = |id: &str| excluded.session(&format!("claude/projects/-z/{id}.jsonl"));
        for id in [
            "in-secret",
            "in-worktree",
            "moved-here",
            "unknown",
            "old-secret",
            "indexed-secret",
        ] {
            assert!(hidden(id), "{id} must stay here");
        }
        for id in ["in-nested", "in-open", "in-plain", "known-open"] {
            assert!(!hidden(id), "{id} still syncs");
        }

        let prompt = |project: &str, id: &str| {
            let project = root.join(project);
            format!(
                "{}\n",
                serde_json::json!({"display": id, "project": project, "sessionId": id})
            )
        };
        let shared = prompt("open", "in-open") + &prompt("plain", "p");
        let private = prompt("secret/sub", "p")
            + &prompt("gone-worktree", "p")
            + &prompt("open", "in-secret")
            + &prompt("never/seen", "p")
            + "not json\n";
        let history = private.clone() + &shared;
        assert_eq!(
            String::from_utf8(excluded.shared_prompts(history.as_bytes())).unwrap(),
            shared
        );
        let everything = Excluded::default();
        assert_eq!(
            everything.shared_prompts(private.as_bytes()),
            private.as_bytes()
        );
        assert!(!everything.session("claude/projects/-z/in-secret.jsonl"));
    }
}
