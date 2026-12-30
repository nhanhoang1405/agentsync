//! Where archived Claude sessions belong on this device, and when they expire.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use walkdir::WalkDir;

use crate::{
    agent::{is_session_id, project_directory_name, reject_symlink_ancestors, session_cwd},
    db::SessionFile,
    model::{Scope, session_id},
    project,
};

/// Sessions without activity on any device for this long are removed.
pub const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// A project directory on this device and its archive key.
#[derive(Debug)]
pub(crate) struct Checkout {
    pub key: String,
    pub root: PathBuf,
}

/// Known projects, then Git clones next to them. Claude Code may never have run
/// in such a clone, but sessions from another device still belong there.
pub(crate) fn checkouts(roots: &BTreeSet<PathBuf>) -> Result<Vec<Checkout>> {
    let parents: BTreeSet<_> = roots.iter().filter_map(|root| root.parent()).collect();
    let siblings: BTreeSet<_> = parents
        .into_iter()
        .filter_map(|parent| fs::read_dir(parent).ok())
        .flat_map(|entries| entries.flatten())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .filter(|path| path.join(".git").is_dir() && !roots.contains(path))
        .collect();
    // Linked worktrees have a `.git` file; prefer the main checkout.
    let (main, linked): (Vec<_>, Vec<_>) =
        roots.iter().partition(|root| !root.join(".git").is_file());
    let mut found = Vec::new();
    for root in main.into_iter().chain(linked).chain(&siblings) {
        // An unusable sibling must not stop the sync.
        match project::context(Scope::Project, Some(root), None) {
            Ok(context) => found.push(Checkout {
                key: context.project_key,
                root: context.project_root,
            }),
            Err(_) if siblings.contains(root) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}

/// Choose the checkout each archived session belongs to. A project also archives
/// sessions of the directories below it, so when several projects hold a session
/// only one named like its original folder is trusted.
pub(crate) fn placements(
    files: &[SessionFile],
    names: &HashMap<String, String>,
    checkouts: &[Checkout],
) -> HashMap<String, PathBuf> {
    let mut local = HashMap::new();
    for checkout in checkouts {
        local.entry(checkout.key.as_str()).or_insert(&checkout.root);
    }
    let mut projects = BTreeMap::<&str, BTreeSet<(&str, &str)>>::new();
    for file in files.iter().filter(|file| file.scope == Scope::Project) {
        if let (Some(id), Some(folder)) = (session_id(&file.path), folder(&file.path)) {
            projects
                .entry(id)
                .or_default()
                .insert((&file.project_key, folder));
        }
    }
    projects
        .into_iter()
        .filter_map(|(id, owners)| {
            let keys: BTreeSet<_> = owners.iter().map(|(key, _)| key).collect();
            let root = owners
                .iter()
                .filter_map(|(key, folder)| {
                    let root = *local.get(key)?;
                    let named = root
                        .file_name()
                        .and_then(|name| name.to_str())
                        .into_iter()
                        .chain(names.get(*key).map(String::as_str))
                        .any(|name| {
                            folder
                                .ends_with(&format!("-{}", project_directory_name(Path::new(name))))
                        });
                    let only_git = key.starts_with("git-") && keys.len() == 1;
                    (named || only_git).then(|| (root.components().count(), root))
                })
                .max()?
                .1;
            Some((id.to_owned(), root.clone()))
        })
        .collect()
}

/// The encoded working directory in an archived session path.
fn folder(path: &str) -> Option<&str> {
    Some(path.strip_prefix("claude/projects/")?.split_once('/')?.0)
}

/// A session on this device: `<folder>/<id>.jsonl` and the files in `<folder>/<id>/`.
#[derive(Debug)]
pub(crate) struct LocalSession {
    pub id: String,
    directory: PathBuf,
    active_at: SystemTime,
}

impl LocalSession {
    #[cfg(test)]
    pub fn new(id: &str, directory: &Path) -> Self {
        Self {
            id: id.to_owned(),
            directory: directory.to_owned(),
            active_at: SystemTime::now(),
        }
    }

    /// The name of the folder that holds the session.
    pub fn folder(&self) -> Option<&str> {
        self.directory.file_name()?.to_str()
    }

    pub fn transcript(&self) -> PathBuf {
        self.directory.join(format!("{}.jsonl", self.id))
    }

    fn companions(&self) -> PathBuf {
        self.directory.join(&self.id)
    }
}

pub(crate) fn local_sessions(projects: &Path) -> Result<Vec<LocalSession>> {
    if !projects
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        return Ok(Vec::new());
    }
    let mut sessions = BTreeMap::<(PathBuf, String), SystemTime>::new();
    for entry in WalkDir::new(projects)
        .min_depth(2)
        .into_iter()
        .filter_entry(|entry| entry.depth() != 2 || entry_session(entry.path()).is_some())
    {
        let entry = entry.with_context(|| format!("could not walk {}", projects.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry.path().strip_prefix(projects)?;
        let mut parts = relative.components();
        let (Some(folder), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(id) = entry_session(Path::new(&name)) else {
            continue;
        };
        let modified = entry.metadata()?.modified()?;
        let active = sessions
            .entry((projects.join(folder), id))
            .or_insert(modified);
        *active = (*active).max(modified);
    }
    Ok(sessions
        .into_iter()
        .map(|((directory, id), active_at)| LocalSession {
            id,
            directory,
            active_at,
        })
        .collect())
}

fn entry_session(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let id = name.strip_suffix(".jsonl").unwrap_or(name);
    is_session_id(id).then(|| id.to_owned())
}

/// Sessions whose newest file, here or in the archive, is older than `RETENTION`.
pub(crate) fn expired(
    files: &[SessionFile],
    local: &[LocalSession],
    now: SystemTime,
) -> BTreeSet<String> {
    let mut active = HashMap::<&str, SystemTime>::new();
    let seen = files
        .iter()
        .filter_map(|file| Some((session_id(&file.path)?, file.active_at)))
        .chain(
            local
                .iter()
                .map(|session| (session.id.as_str(), session.active_at)),
        );
    for (id, time) in seen {
        let newest = active.entry(id).or_insert(time);
        *newest = (*newest).max(time);
    }
    active
        .into_iter()
        .filter(|(_, time)| now.duration_since(*time).is_ok_and(|idle| idle > RETENTION))
        .map(|(id, _)| id.to_owned())
        .collect()
}

/// Delete expired sessions from this device, unless one became active meanwhile.
pub(crate) fn delete_expired(
    projects: &Path,
    expired: &BTreeSet<String>,
    now: SystemTime,
) -> Result<()> {
    if expired.is_empty() {
        return Ok(());
    }
    for session in local_sessions(projects)? {
        if !expired.contains(&session.id)
            || now
                .duration_since(session.active_at)
                .map_or(true, |idle| idle <= RETENTION)
        {
            continue;
        }
        let transcript = session.transcript();
        if transcript.symlink_metadata().is_ok() {
            fs::remove_file(&transcript)
                .with_context(|| format!("could not remove {}", transcript.display()))?;
        }
        let companions = session.companions();
        if companions
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
        {
            fs::remove_dir_all(&companions)
                .with_context(|| format!("could not remove {}", companions.display()))?;
        }
    }
    Ok(())
}

/// Move sessions that sit in another device's folder into their checkout's
/// folder, the only one `claude --resume` lists there. Returns the number moved.
pub(crate) fn relocate(
    projects: &Path,
    placements: &HashMap<String, PathBuf>,
    checkouts: &[Checkout],
    directory_for: impl Fn(&Path) -> Option<String>,
) -> Result<usize> {
    let mut moved = 0;
    for session in local_sessions(projects)? {
        let Some(root) = placements.get(&session.id) else {
            continue;
        };
        let Some(target) = directory_for(root).map(|name| projects.join(name)) else {
            continue;
        };
        // Any clone of the same project is a valid home.
        let key = checkouts
            .iter()
            .find(|checkout| checkout.root == *root)
            .map(|checkout| &checkout.key);
        let at_home = checkouts
            .iter()
            .filter(|checkout| Some(&checkout.key) == key)
            .filter_map(|checkout| directory_for(&checkout.root))
            .any(|name| session.directory == projects.join(name));
        let transcript = session.transcript();
        // Without a recorded directory there is no evidence it is misplaced.
        let Some(cwd) = session_cwd(&transcript) else {
            continue;
        };
        let started_here = cwd.is_dir()
            && directory_for(&cwd).is_some_and(|name| session.directory == projects.join(name));
        let moved_session = LocalSession {
            directory: target,
            ..session
        };
        let destination = moved_session.transcript();
        if at_home
            || started_here
            || destination.symlink_metadata().is_ok()
            || moved_session.companions().symlink_metadata().is_ok()
        {
            continue;
        }
        reject_symlink_ancestors(projects, &destination)?;
        fs::create_dir_all(&moved_session.directory)?;
        // Move the transcript last: it is what makes the session visible.
        let companions = transcript.with_extension("");
        let has_companions = companions
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir());
        if has_companions {
            fs::rename(&companions, moved_session.companions())
                .with_context(|| format!("could not move {}", companions.display()))?;
        }
        if let Err(error) = fs::rename(&transcript, &destination) {
            if has_companions {
                let _ = fs::rename(moved_session.companions(), &companions);
            }
            return Err(error).with_context(|| format!("could not move {}", transcript.display()));
        }
        moved += 1;
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a21";
    const B: &str = "1b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a22";

    fn file(key: &str, folder: &str, id: &str, active_at: SystemTime) -> SessionFile {
        SessionFile {
            scope: Scope::Project,
            project_key: key.into(),
            path: format!("claude/projects/{folder}/{id}.jsonl"),
            active_at,
        }
    }

    fn checkout(key: &str, root: &Path) -> Checkout {
        Checkout {
            key: key.into(),
            root: root.into(),
        }
    }

    fn write_session(projects: &Path, folder: &str, id: &str, cwd: &Path, active_at: SystemTime) {
        let transcript = projects.join(folder).join(format!("{id}.jsonl"));
        let companion = projects.join(folder).join(id).join("tool-results/a.txt");
        fs::create_dir_all(companion.parent().unwrap()).unwrap();
        fs::write(&transcript, serde_json::json!({"cwd": cwd}).to_string()).unwrap();
        fs::write(&companion, "output").unwrap();
        for path in [transcript, companion] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(active_at)
                .unwrap();
        }
    }

    #[test]
    fn sessions_belong_to_their_own_project_and_not_a_directory_above_it() {
        let now = SystemTime::now();
        let checkouts = [
            checkout("local-code", Path::new("/me/code")),
            checkout("git-app", Path::new("/me/code/renamed")),
        ];
        let names = HashMap::from([("git-app".to_owned(), "app".to_owned())]);
        let files = [
            file("local-code", "-other-code-app", A, now),
            file("git-app", "-other-code-app", A, now),
            // Its own project is not cloned here, so it stays where it was.
            file("local-code", "-other-code-missing", B, now),
            file("git-missing", "-other-code-missing", B, now),
        ];
        assert_eq!(
            placements(&files, &names, &checkouts),
            HashMap::from([(A.to_owned(), PathBuf::from("/me/code/renamed"))])
        );
        // A subdirectory of a Git project resumes from the checkout.
        assert_eq!(
            placements(
                &[file("git-app", "-other-app-src", B, now)],
                &names,
                &checkouts
            )[B],
            PathBuf::from("/me/code/renamed")
        );
    }

    #[test]
    fn clones_beside_a_known_project_are_found() {
        let temporary = tempfile::tempdir().unwrap();
        let base = crate::project::canonicalize(temporary.path()).unwrap();
        for name in ["known/.git", "clone/.git", "plain"] {
            fs::create_dir_all(base.join(name)).unwrap();
        }
        let roots: Vec<_> = checkouts(&BTreeSet::from([base.join("known")]))
            .unwrap()
            .into_iter()
            .map(|checkout| checkout.root)
            .collect();
        assert_eq!(roots, [base.join("known"), base.join("clone")]);
    }

    #[test]
    fn only_misplaced_sessions_move_and_moving_is_idempotent() {
        let temporary = tempfile::tempdir().unwrap();
        let projects = temporary.path().join("projects");
        let root = temporary.path().join("app");
        let clone = temporary.path().join("app-2");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&clone).unwrap();
        let encode = |path: &Path| Some(project_directory_name(path));
        let native = "2b8f6c1e-2f4d-4c8a-9e1b-6a7d5c4b3a23";
        let now = SystemTime::now();
        write_session(&projects, "-gone-app", A, Path::new("/gone/app"), now);
        write_session(
            &projects,
            &encode(&clone).unwrap(),
            B,
            Path::new("/gone/app"),
            now,
        );
        let elsewhere = temporary.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        write_session(
            &projects,
            &encode(&elsewhere).unwrap(),
            native,
            &elsewhere,
            now,
        );
        let checkouts = [checkout("git-app", &root), checkout("git-app", &clone)];
        let placements: HashMap<_, _> = [A, B, native]
            .into_iter()
            .map(|id| (id.to_owned(), root.clone()))
            .collect();

        assert_eq!(
            relocate(&projects, &placements, &checkouts, encode).unwrap(),
            1
        );
        let home = projects.join(encode(&root).unwrap());
        assert!(home.join(format!("{A}.jsonl")).is_file());
        assert!(home.join(A).join("tool-results/a.txt").is_file());
        assert!(
            !projects
                .join("-gone-app")
                .join(format!("{A}.jsonl"))
                .exists()
        );
        assert!(!home.join(format!("{B}.jsonl")).exists());
        assert!(!home.join(format!("{native}.jsonl")).exists());
        assert_eq!(
            relocate(&projects, &placements, &checkouts, encode).unwrap(),
            0
        );
    }

    #[test]
    fn sessions_expire_after_thirty_days_without_activity_anywhere() {
        let temporary = tempfile::tempdir().unwrap();
        let projects = temporary.path().join("projects");
        let now = SystemTime::now();
        let day = Duration::from_secs(24 * 60 * 60);
        write_session(&projects, "-app", A, Path::new("/app"), now - 31 * day);
        write_session(&projects, "-app", B, Path::new("/app"), now - 31 * day);
        fs::create_dir_all(projects.join("-app/memory")).unwrap();
        fs::write(projects.join("-app/memory/MEMORY.md"), "notes").unwrap();
        let local = local_sessions(&projects).unwrap();
        assert_eq!(local.len(), 2);

        // B was used on another device; `remote` exists only in the archive.
        let files = [
            file("git-app", "-app", B, now - 29 * day),
            file("git-app", "-app", "remote", now - 31 * day),
        ];
        let old = expired(&files, &local, now);
        assert_eq!(old, BTreeSet::from([A.to_owned(), "remote".to_owned()]));

        delete_expired(&projects, &old, now).unwrap();
        assert!(!projects.join("-app").join(format!("{A}.jsonl")).exists());
        assert!(!projects.join("-app").join(A).exists());
        assert!(projects.join("-app").join(format!("{B}.jsonl")).is_file());
        assert!(projects.join("-app/memory/MEMORY.md").is_file());
    }

    #[test]
    fn a_recent_subagent_or_tool_result_keeps_a_session() {
        let temporary = tempfile::tempdir().unwrap();
        let projects = temporary.path().join("projects");
        let now = SystemTime::now();
        write_session(&projects, "-app", A, Path::new("/app"), now - 2 * RETENTION);
        fs::write(
            projects.join("-app").join(A).join("tool-results/b.txt"),
            "new",
        )
        .unwrap();
        assert!(expired(&[], &local_sessions(&projects).unwrap(), now).is_empty());
    }
}
