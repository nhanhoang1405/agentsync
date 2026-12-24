//! Personal configuration in the Claude home: the portable part of
//! `settings.json`, the key bindings, and the folders of agents, commands,
//! rules, output styles, workflows and themes.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

use super::{
    Discovery, WriteOutcome,
    files::{collect_file, collect_tree, is_hidden, reject_symlink_ancestors, write_file},
};
use crate::model::{RemoteResource, ResourceKind, Scope, SyncContext, sha256};

const SETTINGS: &str = "settings.json";
const KEY_BINDINGS: &str = "keybindings.json";
const DIRECTORIES: [&str; 6] = [
    "agents",
    "commands",
    "rules",
    "output-styles",
    "workflows",
    "themes",
];

/// Settings that mean the same on every device. Everything else stays local:
/// `env` can hold secrets, `permissions` name local paths, and `hooks` would
/// run commands chosen by anyone who can write to the archive.
const PORTABLE_SETTINGS: [&str; 8] = [
    "theme",
    "editorMode",
    "model",
    "modelSettings",
    "effortLevel",
    "alwaysThinkingEnabled",
    "attribution",
    "enabledPlugins",
];

/// Plugin sources that no marketplace offers for installation.
const BUNDLED_MARKETPLACES: [&str; 3] = ["builtin", "inline", "skills-dir"];

/// A plugin the settings enable that this device lacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingPlugin {
    /// `name@marketplace`
    pub id: String,
    /// The marketplace, when it has to be added first.
    pub unknown_marketplace: Option<String>,
}

pub struct ConfigurationAdapter {
    home: PathBuf,
}

impl ConfigurationAdapter {
    /// `home` is the Claude configuration directory.
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }

    pub fn discover(&self, context: &SyncContext, discovery: &mut Discovery) -> Result<()> {
        if context.scope != Scope::Global {
            return Ok(());
        }
        let kind = ResourceKind::Config;
        let mut found = Discovery::default();
        for name in [SETTINGS, KEY_BINDINGS] {
            let path = self.home.join(name);
            if path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_file())
            {
                collect_file(&path, name.into(), kind, &mut found)?;
            }
        }
        found.resources.retain_mut(|file| {
            if file.path != SETTINGS {
                return true;
            }
            // Without a portable setting there is nothing to offer other devices.
            let portable = parse(&file.content).and_then(portable_settings);
            let kept = portable.is_some();
            file.content = portable.unwrap_or_default();
            kept
        });
        for name in DIRECTORIES {
            collect_tree(
                &self.home.join(name),
                Path::new(name),
                kind,
                &mut found,
                |entry| entry.depth() == 0 || !is_hidden(entry.path()),
                |path| !is_hidden(path),
            )?;
        }
        discovery.resources.append(&mut found.resources);
        discovery.warnings.append(&mut found.warnings);
        Ok(())
    }

    pub fn destination(&self, context: &SyncContext, resource: &RemoteResource) -> Result<PathBuf> {
        crate::model::validate_relative_path(&resource.path)?;
        let path = resource.path.as_str();
        let in_folder = path.split_once('/').is_some_and(|(folder, rest)| {
            DIRECTORIES.contains(&folder) && !rest.split('/').any(|part| part.starts_with('.'))
        });
        if context.scope != Scope::Global
            || !(in_folder || [SETTINGS, KEY_BINDINGS].contains(&path))
        {
            bail!("remote configuration path `{path}` is invalid");
        }
        Ok(self.home.join(path))
    }

    pub fn write(&self, context: &SyncContext, resource: &RemoteResource) -> Result<WriteOutcome> {
        let destination = self.destination(context, resource)?;
        reject_symlink_ancestors(&self.home, &destination)?;
        if resource.path != SETTINGS {
            return write_file(&destination, resource, resource.modified_at);
        }
        let content = merge_settings(read(&destination)?.as_deref(), &resource.content)
            .with_context(|| format!("could not update {}", destination.display()))?;
        let merged = RemoteResource {
            sha256: sha256(&content),
            content,
            ..resource.clone()
        };
        // The file also holds local settings, so the archived date is not its own.
        write_file(&destination, &merged, None)
    }

    /// Whether this is a settings file that a sync can neither read nor update.
    pub(crate) fn is_unreadable(&self, path: &str) -> bool {
        path == SETTINGS
            && fs::read(self.home.join(path)).is_ok_and(|content| parse(&content).is_none())
    }

    /// Plugins that are enabled in the settings but not installed here. Sync
    /// carries the list only; installing them is up to the user.
    pub fn missing_plugins(&self) -> Vec<MissingPlugin> {
        let settings = self.object(SETTINGS);
        let Some(Value::Object(enabled)) = settings.get("enabledPlugins") else {
            return Vec::new();
        };
        let installed = self.object("plugins/installed_plugins.json");
        let marketplaces = self.object("plugins/known_marketplaces.json");
        let is_installed = |id: &str| {
            installed
                .get("plugins")
                .and_then(|plugins| plugins.get(id))
                .is_some_and(|entries| entries.as_array().is_none_or(|list| !list.is_empty()))
        };
        enabled
            .iter()
            .filter(|(id, value)| **value != Value::Bool(false) && !is_installed(id))
            .filter_map(|(id, _)| {
                let (name, marketplace) = id.split_once('@')?;
                // The archive supplied this name and the user may paste it into a shell.
                let is_plain = |text: &str| {
                    text.starts_with(|first: char| first.is_ascii_alphanumeric())
                        && text
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                };
                (is_plain(name)
                    && is_plain(marketplace)
                    && !BUNDLED_MARKETPLACES.contains(&marketplace))
                .then(|| MissingPlugin {
                    id: id.clone(),
                    unknown_marketplace: (!marketplaces.contains_key(marketplace))
                        .then(|| marketplace.to_owned()),
                })
            })
            .collect()
    }

    fn object(&self, path: &str) -> Map<String, Value> {
        fs::read(self.home.join(path))
            .ok()
            .and_then(|content| parse(&content))
            .unwrap_or_default()
    }
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn parse(content: &[u8]) -> Option<Map<String, Value>> {
    serde_json::from_slice(content).ok()
}

/// The portable settings in one fixed layout, so that equal settings are equal
/// files on every device. `None` if there are none.
fn portable_settings(mut settings: Map<String, Value>) -> Option<Vec<u8>> {
    settings.retain(|key, _| PORTABLE_SETTINGS.contains(&key.as_str()));
    if settings.is_empty() {
        return None;
    }
    let mut settings = Value::Object(settings);
    settings.sort_all_objects();
    Some(to_text(&settings))
}

fn to_text(settings: &Value) -> Vec<u8> {
    format!("{settings:#}\n").into_bytes()
}

/// Put archived settings into a settings file without touching its other keys.
fn merge_settings(existing: Option<&[u8]>, archived: &[u8]) -> Result<Vec<u8>> {
    let archived = parse(archived).context("the archived settings are not a JSON object")?;
    let mut settings = match existing {
        Some(content) => {
            parse(content).context("the settings are not valid JSON; correct them first")?
        }
        None => Map::new(),
    };
    let mut changed = existing.is_none();
    for key in PORTABLE_SETTINGS {
        match archived.get(key) {
            Some(value) if settings.get(key) != Some(value) => {
                settings.insert(key.to_owned(), value.clone());
            }
            None if settings.contains_key(key) => {
                settings.shift_remove(key);
            }
            _ => continue,
        }
        changed = true;
    }
    Ok(match existing {
        Some(content) if !changed => content.to_vec(),
        _ => to_text(&Value::Object(settings)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LocalResource, Visibility};

    fn global(home: &Path) -> SyncContext {
        SyncContext {
            scope: Scope::Global,
            project_root: home.to_path_buf(),
            project_key: String::new(),
        }
    }

    fn remote(path: &str, content: &str) -> RemoteResource {
        RemoteResource {
            kind: ResourceKind::Config,
            path: path.into(),
            content: content.into(),
            sha256: sha256(content.as_bytes()),
            visibility: Visibility::Private,
            author_email: "author@example.com".into(),
            sync_version: 1,
            size: 0,
            modified_at: None,
        }
    }

    fn discover(adapter: &ConfigurationAdapter) -> Vec<LocalResource> {
        let mut discovery = Discovery::default();
        adapter
            .discover(&global(&adapter.home), &mut discovery)
            .unwrap();
        discovery.resources.sort_by(|a, b| a.path.cmp(&b.path));
        discovery.resources
    }

    #[test]
    fn only_portable_settings_leave_the_device() {
        let home = tempfile::tempdir().unwrap();
        let adapter = ConfigurationAdapter::new(home.path().into());
        for (path, content) in [
            (
                SETTINGS,
                r#"{"env":{"TOKEN":"secret"},"theme":"dark","hooks":{},"permissions":{},"enabledPlugins":{"b@m":true,"a@m":false}}"#,
            ),
            (KEY_BINDINGS, "{}"),
            ("agents/reviewer.md", "agent"),
            ("commands/team/ship.md", "command"),
            ("rules/.draft.md", "hidden"),
            ("workflows/.git/config", "hidden"),
            ("settings.local.json", "{}"),
            (".credentials.json", "secret"),
            ("plugins/installed_plugins.json", "{}"),
        ] {
            let path = home.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let found = discover(&adapter);
        let paths: Vec<_> = found.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "agents/reviewer.md",
                "commands/team/ship.md",
                KEY_BINDINGS,
                SETTINGS
            ]
        );
        assert_eq!(
            String::from_utf8_lossy(&found[3].content),
            "{\n  \"enabledPlugins\": {\n    \"a@m\": false,\n    \"b@m\": true\n  },\n  \"theme\": \"dark\"\n}\n"
        );

        // Local settings alone, or broken ones, are not offered.
        for (content, unreadable) in [(r#"{"env":{}}"#, false), ("{", true), ("[]", true)] {
            fs::write(home.path().join(SETTINGS), content).unwrap();
            assert!(discover(&adapter).iter().all(|file| file.path != SETTINGS));
            assert_eq!(adapter.is_unreadable(SETTINGS), unreadable, "{content}");
        }
    }

    #[test]
    fn archived_settings_change_only_portable_keys() {
        let home = tempfile::tempdir().unwrap();
        let adapter = ConfigurationAdapter::new(home.path().into());
        let context = global(home.path());
        let path = home.path().join(SETTINGS);
        let archived = remote(
            SETTINGS,
            "{\n  \"attribution\": {\n    \"commit\": \"\"\n  },\n  \"env\": {\n    \"X\": \"1\"\n  },\n  \"hooks\": {},\n  \"theme\": \"dark\"\n}\n",
        );
        assert_eq!(
            adapter.write(&context, &archived).unwrap(),
            WriteOutcome::Created
        );
        let created = fs::read_to_string(&path).unwrap();
        assert!(!created.contains("env") && !created.contains("hooks"));

        let local = r#"{"zeta":1,"theme":"light","env":{"b":"2","a":"1"},"model":"opus","attribution":{"commit":""}}"#;
        fs::write(&path, local).unwrap();
        assert_eq!(
            adapter.write(&context, &archived).unwrap(),
            WriteOutcome::Updated
        );
        // The order of the file stays, and a setting removed elsewhere goes.
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\n  \"zeta\": 1,\n  \"theme\": \"dark\",\n  \"env\": {\n    \"b\": \"2\",\n    \"a\": \"1\"\n  },\n  \"attribution\": {\n    \"commit\": \"\"\n  }\n}\n"
        );

        // Settings that already match keep their own formatting.
        let same = r#"{"attribution":{"commit":""},"theme":"dark"}"#;
        fs::write(&path, same).unwrap();
        assert_eq!(
            adapter.write(&context, &archived).unwrap(),
            WriteOutcome::Unchanged
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), same);

        fs::write(&path, "{ broken").unwrap();
        assert!(adapter.write(&context, &archived).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ broken");
    }

    #[test]
    fn remote_paths_must_name_a_configuration_file() {
        let home = tempfile::tempdir().unwrap();
        let adapter = ConfigurationAdapter::new(home.path().into());
        let mut context = global(home.path());
        assert!(
            adapter
                .destination(&context, &remote("themes/a/b.json", ""))
                .is_ok()
        );
        for invalid in [
            "settings.local.json",
            ".credentials.json",
            "agents",
            "agents/.hidden",
            "agents/../settings.local.json",
            "plugins/installed_plugins.json",
            "hooks/run.sh",
        ] {
            let resource = remote(invalid, "");
            assert!(
                adapter.destination(&context, &resource).is_err(),
                "{invalid}"
            );
        }
        context.scope = Scope::Project;
        assert!(
            adapter
                .destination(&context, &remote(SETTINGS, ""))
                .is_err()
        );
    }

    #[test]
    fn enabled_plugins_that_are_not_installed_are_reported() {
        let home = tempfile::tempdir().unwrap();
        let adapter = ConfigurationAdapter::new(home.path().into());
        assert!(adapter.missing_plugins().is_empty());
        fs::write(
            home.path().join(SETTINGS),
            r#"{"enabledPlugins":{"here@official":true,"off@official":false,"gone@official":true,"new@team":true,"mine@skills-dir":true,"x@y; rm -rf ~":true,"-x@official":true}}"#,
        )
        .unwrap();
        fs::create_dir(home.path().join("plugins")).unwrap();
        fs::write(
            home.path().join("plugins/installed_plugins.json"),
            r#"{"version":2,"plugins":{"here@official":[{"scope":"user"}],"gone@official":[]}}"#,
        )
        .unwrap();
        fs::write(
            home.path().join("plugins/known_marketplaces.json"),
            r#"{"official":{}}"#,
        )
        .unwrap();
        let missing = |id: &str, marketplace: Option<&str>| MissingPlugin {
            id: id.into(),
            unknown_marketplace: marketplace.map(Into::into),
        };
        assert_eq!(
            adapter.missing_plugins(),
            [
                missing("gone@official", None),
                missing("new@team", Some("team"))
            ]
        );
    }
}
