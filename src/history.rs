//! Claude Code JSONL session parsing for human-friendly chat rendering.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use walkdir::WalkDir;

const MAX_SESSION_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileFingerprint {
    length: u64,
    modified_at: Option<SystemTime>,
}

#[derive(Clone, Debug)]
struct CachedSummary {
    fingerprint: FileFingerprint,
    summary: SessionSummary,
}

static SESSION_SUMMARIES: OnceLock<Mutex<HashMap<PathBuf, CachedSummary>>> = OnceLock::new();

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub id: String,
    pub path: String,
    pub project_path: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub started_at: Option<String>,
    pub modified_at: Option<String>,
    pub message_count: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSession {
    pub summary: SessionSummary,
    pub messages: Vec<ChatMessage>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    pub timestamp: Option<String>,
}

/// Summarize `<project>/<session>.jsonl` transcripts under Claude Code's `projects/`.
pub fn discover_sessions(sessions_root: &Path) -> Result<Vec<SessionSummary>> {
    if !sessions_root.is_dir() {
        return Ok(Vec::new());
    }
    let cache = SESSION_SUMMARIES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache
        .lock()
        .map_err(|_| anyhow::anyhow!("session summary cache is unavailable"))?;
    let mut sessions = Vec::new();
    let mut seen = HashSet::new();
    let entries = WalkDir::new(sessions_root)
        .follow_links(false)
        .follow_root_links(false)
        .min_depth(2)
        .max_depth(2);
    for entry in entries {
        let entry = entry
            .with_context(|| format!("could not scan sessions in {}", sessions_root.display()))?;
        if is_session_file(&entry) {
            let path = entry.path().to_path_buf();
            seen.insert(path.clone());
            let metadata = match entry.metadata() {
                Ok(metadata) if metadata.len() <= MAX_SESSION_BYTES => metadata,
                _ => continue,
            };
            let fingerprint = FileFingerprint {
                length: metadata.len(),
                modified_at: metadata.modified().ok(),
            };
            let summary = match cache.get(&path) {
                Some(cached) if cached.fingerprint == fingerprint => cached.summary.clone(),
                _ => match read_session_summary(&path, &metadata) {
                    Ok(summary) => {
                        cache.insert(
                            path,
                            CachedSummary {
                                fingerprint,
                                summary: summary.clone(),
                            },
                        );
                        summary
                    }
                    Err(_) => continue,
                },
            };
            sessions.push(summary);
        }
    }
    cache.retain(|path, _| !path.starts_with(sessions_root) || seen.contains(path));
    sessions.sort_by(|left, right| right.started_at.cmp(&left.started_at));
    Ok(sessions)
}

/// Clear cached summaries after a history pull changes local session files.
pub fn clear_session_cache() {
    if let Some(cache) = SESSION_SUMMARIES.get()
        && let Ok(mut cache) = cache.lock()
    {
        cache.clear();
    }
}

pub fn read_session(path: &Path) -> Result<ChatSession> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("could not inspect session {}", path.display()))?;
    if metadata.len() > MAX_SESSION_BYTES {
        bail!("session is larger than 64 MiB");
    }

    let file =
        File::open(path).with_context(|| format!("could not open session {}", path.display()))?;
    let records = BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .collect::<Vec<_>>();

    let mut identity = SessionIdentity::default();
    for record in &records {
        identity.observe(record);
    }
    let messages = records
        .iter()
        .filter_map(claude_message)
        .collect::<Vec<_>>();
    let description = messages
        .iter()
        .find(|message| message.role == "user" && !is_context_message(&message.content))
        .map(|message| summarize(&message.content, 240))
        .unwrap_or_default();
    let modified_at = metadata.modified().ok().map(system_time_text);

    Ok(ChatSession {
        summary: SessionSummary {
            id: identity.id(path),
            path: path.display().to_string(),
            started_at: identity.started_at(),
            project_path: identity.project_path.clone(),
            title: identity.title(&description),
            description,
            modified_at,
            message_count: messages.len(),
        },
        messages,
    })
}

fn read_session_summary(path: &Path, metadata: &fs::Metadata) -> Result<SessionSummary> {
    let file =
        File::open(path).with_context(|| format!("could not open session {}", path.display()))?;
    summarize_reader(path, metadata.modified().ok(), BufReader::new(file))
}

pub(crate) fn summarize_reader(
    path: &Path,
    modified: Option<SystemTime>,
    reader: impl BufRead,
) -> Result<SessionSummary> {
    let mut identity = SessionIdentity::default();
    let mut message_count = 0;
    let mut description = None;

    for line in reader.lines().map_while(Result::ok) {
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        identity.observe(&record);
        if let Some(message) = claude_message(&record) {
            message_count += 1;
            remember_description(&mut description, &message);
        }
    }

    let description = description.unwrap_or_default();
    Ok(SessionSummary {
        id: identity.id(path),
        path: path.display().to_string(),
        started_at: identity.started_at(),
        project_path: identity.project_path.clone(),
        title: identity.title(&description),
        description,
        modified_at: modified.map(system_time_text),
        message_count,
    })
}

#[derive(Default)]
struct SessionIdentity {
    id: Option<String>,
    project_path: String,
    first_timestamp: Option<String>,
    /// Claude Code titles, ordered by precedence: custom, generated, summary.
    titles: [Option<String>; 3],
}

impl SessionIdentity {
    fn observe(&mut self, record: &Value) {
        self.first_timestamp = self
            .first_timestamp
            .take()
            .or_else(|| timestamp(Some(record)));
        let title = match record.get("type").and_then(Value::as_str) {
            Some("custom-title") => Some((0, "customTitle")),
            Some("ai-title") => Some((1, "aiTitle")),
            Some("summary") => Some((2, "summary")),
            _ => None,
        };
        if let Some((rank, field)) = title
            && let Some(text) = record.get(field).and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            // The newest title record wins, as in Claude Code's resume picker.
            self.titles[rank] = Some(text.trim().to_owned());
        }
        if record.get("sessionId").is_none() {
            return;
        }
        if self.id.is_none() {
            self.id = record
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        if self.project_path.is_empty() {
            self.project_path = record
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
        }
    }

    fn id(&self, path: &Path) -> String {
        self.id
            .clone()
            .or_else(|| path.file_stem()?.to_str().map(str::to_owned))
            .unwrap_or_else(|| path.display().to_string())
    }

    fn title(&self, description: &str) -> String {
        self.titles
            .iter()
            .flatten()
            .next()
            .map_or_else(|| session_title(description), |title| summarize(title, 72))
    }

    fn started_at(&self) -> Option<String> {
        self.first_timestamp.clone()
    }
}

fn claude_message(record: &Value) -> Option<ChatMessage> {
    let role = record.get("type")?.as_str()?;
    if !matches!(role, "user" | "assistant")
        || record.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || record.get("isMeta").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let content = content_text(record.pointer("/message/content")?);
    (!content.trim().is_empty()).then(|| ChatMessage {
        role: role.to_owned(),
        content,
        timestamp: timestamp(Some(record)),
    })
}

fn remember_description(title: &mut Option<String>, message: &ChatMessage) {
    if title.is_none() && message.role == "user" && !is_context_message(&message.content) {
        *title = Some(summarize(&message.content, 240));
    }
}

pub fn validated_session_path(sessions_root: &Path, requested: &Path) -> Result<PathBuf> {
    let root = fs::canonicalize(sessions_root).with_context(|| {
        format!(
            "sessions directory {} does not exist",
            sessions_root.display()
        )
    })?;
    let path = fs::canonicalize(requested)
        .with_context(|| format!("session {} does not exist", requested.display()))?;
    if !path.starts_with(&root)
        || path.extension().and_then(|value| value.to_str()) != Some("jsonl")
    {
        bail!("session path is outside the agent sessions directory");
    }
    Ok(path)
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn timestamp(record: Option<&Value>) -> Option<String> {
    record?
        .get("timestamp")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn session_title(description: &str) -> String {
    if description.is_empty() {
        "Untitled session".into()
    } else {
        summarize(description, 72)
    }
}

fn summarize(content: &str, limit: usize) -> String {
    let compact = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut characters = compact.chars();
    let title = characters.by_ref().take(limit).collect::<String>();
    if characters.next().is_some() {
        format!("{title}…")
    } else {
        title
    }
}

fn is_context_message(content: &str) -> bool {
    let content = content.trim_start();
    ["<skill", "<command-", "<local-command-", "<system-reminder"]
        .iter()
        .any(|prefix| content.starts_with(prefix))
}

fn system_time_text(time: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339()
}

fn is_session_file(entry: &walkdir::DirEntry) -> bool {
    entry.file_type().is_file()
        && !entry.path_is_symlink()
        && entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_line(text: &str, timestamp: &str) -> String {
        serde_json::json!({"type": "user", "sessionId": "session-id", "cwd": "/work/project",
            "timestamp": timestamp, "message": {"content": [{"type": "text", "text": text}]}})
        .to_string()
    }

    #[test]
    fn streamed_summary_matches_the_full_session() {
        clear_session_cache();
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("session.jsonl");
        let content = [
            claude_line("# Build the app", "2026-01-01T00:00:00Z"),
            serde_json::json!({"type": "assistant", "sessionId": "session-id",
                "timestamp": "2026-01-01T00:01:00Z", "isSidechain": true,
                "message": {"content": "hidden"}})
            .to_string(),
        ]
        .join("\n");
        fs::write(&path, content).unwrap();

        let full = read_session(&path).unwrap().summary;
        let streamed = read_session_summary(&path, &fs::metadata(&path).unwrap()).unwrap();
        assert_eq!(full.id, "session-id");
        assert_eq!(full.project_path, "/work/project");
        assert_eq!(full.message_count, 1);
        assert_eq!(streamed.id, full.id);
        assert_eq!(streamed.project_path, full.project_path);
        assert_eq!(streamed.title, full.title);
        assert_eq!(streamed.started_at, full.started_at);
        assert_eq!(streamed.message_count, full.message_count);
    }

    #[test]
    fn claude_titles_prefer_custom_then_generated_names() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("session.jsonl");
        let record = |value: serde_json::Value| value.to_string();
        let mut lines = vec![
            record(
                serde_json::json!({"type": "user", "sessionId": "s", "cwd": "/work", "isMeta": true,
                "message": {"content": "<local-command-caveat>ignored</local-command-caveat>"}}),
            ),
            record(
                serde_json::json!({"type": "user", "sessionId": "s", "cwd": "/work",
                "message": {"content": "<command-name>/config</command-name>"}}),
            ),
            record(
                serde_json::json!({"type": "user", "sessionId": "s", "cwd": "/work",
                "message": {"content": "Fix the login page"}}),
            ),
        ];
        fs::write(&path, lines.join("\n")).unwrap();
        let summary = read_session(&path).unwrap().summary;
        assert_eq!(summary.title, "Fix the login page");
        assert_eq!(summary.message_count, 2);

        lines.push(record(
            serde_json::json!({"type": "ai-title", "aiTitle": "Login fix", "sessionId": "s"}),
        ));
        fs::write(&path, lines.join("\n")).unwrap();
        assert_eq!(read_session(&path).unwrap().summary.title, "Login fix");

        lines.push(record(
            serde_json::json!({"type": "custom-title", "customTitle": "Mine", "sessionId": "s"}),
        ));
        lines.push(record(
            serde_json::json!({"type": "ai-title", "aiTitle": "Later", "sessionId": "s"}),
        ));
        fs::write(&path, lines.join("\n")).unwrap();
        let file = File::open(&path).unwrap();
        let streamed = summarize_reader(&path, None, BufReader::new(file)).unwrap();
        assert_eq!(streamed.title, "Mine");
        assert_eq!(streamed.description, "Fix the login page");
    }

    #[test]
    fn discovery_reloads_a_changed_session() {
        clear_session_cache();
        let temporary = tempfile::tempdir().unwrap();
        let project = temporary.path().join("-work-project");
        fs::create_dir(&project).unwrap();
        let path = project.join("session.jsonl");
        let message = |text: &str| claude_line(text, "2026-01-01T00:00:00Z");
        fs::write(&path, message("first")).unwrap();
        assert_eq!(
            discover_sessions(temporary.path()).unwrap()[0].message_count,
            1
        );

        fs::write(
            &path,
            format!("{}\n{}", message("first"), message("second")),
        )
        .unwrap();
        assert_eq!(
            discover_sessions(temporary.path()).unwrap()[0].message_count,
            2
        );
    }
}
