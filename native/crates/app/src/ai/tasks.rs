//! Persisted agent tasks, following OpenIDEA's task list: every workspace's tasks survive a restart in
//! `~/.rscode/tasks.json`, keyed by the workspace root, with their transcript, worktree branch and status.
//! The live ACP session itself belongs to the agent process; a restored task can still be read and continued
//! with a fresh agent session.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::config::home_dir;

const MAX_TASKS_PER_WORKSPACE: usize = 100;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskStore {
    /// Workspace root key (`root_key`) -> tasks of that workspace.
    pub workspaces: BTreeMap<String, Vec<StoredTask>>,
}

/// One saved message line of a task transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredMessage {
    /// `user`, `assistant`, `tool` or `error`.
    pub role: String,
    pub text: String,
}

/// One saved task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StoredTask {
    pub id: u64,
    pub title: String,
    /// The task's working directory when it runs in a Git worktree.
    pub cwd: Option<String>,
    pub worktree_branch: Option<String>,
    pub agent_label: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub messages: Vec<StoredMessage>,
    pub stopped: bool,
    pub needs_input: bool,
    pub failed: bool,
}

impl Default for StoredTask {
    fn default() -> Self {
        StoredTask {
            id: 0,
            title: String::new(),
            cwd: None,
            worktree_branch: None,
            agent_label: None,
            created_ms: 0,
            updated_ms: 0,
            messages: Vec::new(),
            stopped: false,
            needs_input: false,
            failed: false,
        }
    }
}

pub fn tasks_path() -> PathBuf {
    home_dir().join(".rscode").join("tasks.json")
}

/// Stable key of a workspace in the task store: the root path with forward slashes, without a Windows verbatim
/// or URI-style prefix, lowercased on Windows.
pub fn root_key(root: &Path) -> String {
    let mut text = root.to_string_lossy().replace('\\', "/");
    if let Some(rest) = text.strip_prefix("//?/").or_else(|| text.strip_prefix("//./")) {
        text = rest.to_string();
    }
    if text.starts_with('/') && text.as_bytes().get(2) == Some(&b':') {
        text = text[1..].to_string();
    }
    let trimmed = text.trim_end_matches('/').to_string();
    if cfg!(windows) { trimmed.to_lowercase() } else { trimmed }
}

pub fn load() -> TaskStore {
    let Ok(text) = std::fs::read_to_string(tasks_path()) else { return TaskStore::default() };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save(store: &TaskStore) {
    let path = tasks_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(store) {
        let _ = std::fs::write(path, text);
    }
}

/// Replaces one workspace's saved tasks, keeping the newest `MAX_TASKS_PER_WORKSPACE` in memory.
pub fn save_workspace(root: &Path, mut tasks: Vec<StoredTask>) {
    tasks.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
    tasks.truncate(MAX_TASKS_PER_WORKSPACE);
    let mut store = load();
    let key = root_key(root);
    if tasks.is_empty() {
        store.workspaces.remove(&key);
    } else {
        store.workspaces.insert(key, tasks);
    }
    save(&store);
}

pub fn time_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map(|duration| duration.as_millis() as u64).unwrap_or(0)
}

pub fn from_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_key_normalizes_slashes() {
        let key = root_key(Path::new("C:\\work\\app\\"));
        assert_eq!(key, "c:/work/app");
        assert_eq!(root_key(Path::new("\\\\?\\C:\\work\\app")), "c:/work/app");
        assert_eq!(root_key(Path::new("/C:/work/app")), "c:/work/app");
        assert_eq!(root_key(Path::new("/home/me/app")), "/home/me/app");
    }

    #[test]
    fn stored_task_round_trips_through_json() {
        let task = StoredTask {
            id: 7,
            title: "Fix the login bug".into(),
            cwd: Some("C:/work/app.worktrees/fix-the-login-bug".into()),
            worktree_branch: Some("agent/fix-the-login-bug".into()),
            agent_label: Some("Claude Code".into()),
            created_ms: 10,
            updated_ms: 20,
            messages: vec![StoredMessage { role: "user".into(), text: "Fix it".into() }, StoredMessage { role: "assistant".into(), text: "Done".into() }],
            stopped: false,
            needs_input: false,
            failed: false,
        };
        let text = serde_json::to_string(&task).unwrap();
        let restored: StoredTask = serde_json::from_str(&text).unwrap();
        assert_eq!(restored, task);
    }
}