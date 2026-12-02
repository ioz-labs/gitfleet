use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::RwLock;

/// Maximum number of command log entries kept in memory. Older entries are evicted first so a
/// long-running session never grows without bound (each entry may carry ~3 KB of previews).
pub const COMMAND_LOG_CAPACITY: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandLogEntry {
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub repo_path: Option<String>,
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_preview: Option<String>,
    pub stderr_preview: Option<String>,
}

#[derive(Default)]
pub struct CommandLogStore {
    entries: RwLock<VecDeque<CommandLogEntry>>,
}

impl CommandLogStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, entry: CommandLogEntry) {
        if let Ok(mut guard) = self.entries.write() {
            while guard.len() >= COMMAND_LOG_CAPACITY {
                guard.pop_front();
            }
            guard.push_back(entry);
        }
    }

    pub fn list(&self) -> Vec<CommandLogEntry> {
        self.entries
            .read()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Number of entries currently held (cheap: no cloning).
    pub fn len(&self) -> usize {
        self.entries.read().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Runs `f` against the entries (oldest first) under the read lock without cloning them.
    pub fn with_entries<R>(&self, f: impl FnOnce(&VecDeque<CommandLogEntry>) -> R) -> R {
        match self.entries.read() {
            Ok(g) => f(&g),
            Err(_) => f(&VecDeque::new()),
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.entries.write() {
            guard.clear();
        }
    }

    pub fn export_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(&self.list())
    }
}
