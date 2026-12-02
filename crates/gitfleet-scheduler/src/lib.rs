use gitfleet_core::{AppEvent, EventBus};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledFetchConfig {
    pub enabled: bool,
    pub interval_secs: u64,
}

impl Default for ScheduledFetchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 300,
        }
    }
}

/// A burst of filesystem events is reported only once it has been quiet for this long...
const WATCH_QUIET_PERIOD: Duration = Duration::from_millis(400);
/// ...or once it has been pending this long (continuous writes such as a long build still refresh).
const WATCH_MAX_DELAY: Duration = Duration::from_millis(2500);

#[derive(Debug, Default)]
struct DirtyState {
    fs: bool,
    refs: bool,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl DirtyState {
    fn mark(&mut self, refs: bool) {
        let now = Instant::now();
        self.fs = true;
        self.refs |= refs;
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    fn is_ready(&self) -> bool {
        if !self.fs && !self.refs {
            return false;
        }
        let quiet = self.last.is_none_or(|t| t.elapsed() >= WATCH_QUIET_PERIOD);
        let overdue = self.first.is_some_and(|t| t.elapsed() >= WATCH_MAX_DELAY);
        quiet || overdue
    }
}

/// Changes reported by the repository watcher since the last [`SchedulerService::take_watch_changes`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WatchChanges {
    /// Any relevant working-tree or `.git/index` change (status must be reloaded).
    pub fs: bool,
    /// Refs / HEAD / logs / stash metadata changed (graph, branches, tags... must be reloaded).
    pub refs: bool,
}

/// Manages periodic remote fetch and live repository filesystem watching (`notify`).
pub struct SchedulerService {
    config: RwLock<ScheduledFetchConfig>,
    last_fetch: Mutex<Instant>,
    watcher: Mutex<Option<RecommendedWatcher>>,
    watched_path: Mutex<Option<PathBuf>>,
    dirty: Arc<Mutex<DirtyState>>,
    events: EventBus,
}

impl SchedulerService {
    pub fn new(events: EventBus) -> Self {
        Self {
            config: RwLock::new(ScheduledFetchConfig::default()),
            last_fetch: Mutex::new(Instant::now()),
            watcher: Mutex::new(None),
            watched_path: Mutex::new(None),
            dirty: Arc::new(Mutex::new(DirtyState::default())),
            events,
        }
    }

    pub fn config(&self) -> ScheduledFetchConfig {
        self.config.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn set_config(&self, cfg: ScheduledFetchConfig) {
        if let Ok(mut guard) = self.config.write() {
            *guard = cfg;
        }
        if let Ok(mut last) = self.last_fetch.lock() {
            *last = Instant::now();
        }
    }

    /// Starts watching `repo_path` for external file changes using OS-native `notify`.
    pub fn watch_repo(&self, repo_path: &Path) {
        if let Ok(mut wp) = self.watched_path.lock() {
            if wp.as_deref() == Some(repo_path) {
                return;
            }
            *wp = Some(repo_path.to_path_buf());
        }

        if let Ok(mut d) = self.dirty.lock() {
            *d = DirtyState::default();
        }
        let dirty = self.dirty.clone();
        let root = repo_path.to_path_buf();
        let ignores = Arc::new(RwLock::new(build_root_ignore(&root)));
        let watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            let Ok(ev) = res else {
                return;
            };
            if ev.kind.is_access() {
                return;
            }
            // Rebuild the ignore matcher when the root `.gitignore` / `info/exclude` changes.
            if ev.paths.iter().any(|p| is_root_ignore_file(&root, p))
                && let Ok(mut g) = ignores.write()
            {
                *g = build_root_ignore(&root);
            }
            let mut relevant = false;
            let mut refs = false;
            if let Ok(gi) = ignores.read() {
                for p in &ev.paths {
                    match classify_watch_path(&root, p, &gi) {
                        WatchPathKind::Noise => {}
                        WatchPathKind::Worktree => relevant = true,
                        WatchPathKind::GitRefs => {
                            relevant = true;
                            refs = true;
                        }
                    }
                }
            }
            if relevant && let Ok(mut d) = dirty.lock() {
                d.mark(refs);
            }
        });

        if let Ok(mut w) = watcher
            && w.watch(repo_path, RecursiveMode::Recursive).is_ok()
            && let Ok(mut guard) = self.watcher.lock()
        {
            *guard = Some(w);
        }
    }

    pub fn stop_watching(&self) {
        if let Ok(mut guard) = self.watcher.lock() {
            *guard = None;
        }
        if let Ok(mut wp) = self.watched_path.lock() {
            *wp = None;
        }
        if let Ok(mut d) = self.dirty.lock() {
            *d = DirtyState::default();
        }
    }

    /// True when a debounced batch of watcher changes is ready to be consumed.
    pub fn has_watch_changes_ready(&self) -> bool {
        self.dirty.lock().is_ok_and(|d| d.is_ready())
    }

    /// Returns (and clears) the debounced watcher changes once a burst of filesystem events has
    /// settled; returns `None` while events are still arriving (or nothing changed).
    pub fn take_watch_changes(&self) -> Option<WatchChanges> {
        let mut d = self.dirty.lock().ok()?;
        if !d.is_ready() {
            return None;
        }
        let out = WatchChanges {
            fs: d.fs || d.refs,
            refs: d.refs,
        };
        *d = DirtyState::default();
        Some(out)
    }

    /// True when scheduled background fetch is enabled and its interval has elapsed (no reset).
    pub fn scheduled_fetch_due(&self) -> bool {
        let cfg = self.config();
        if !cfg.enabled || cfg.interval_secs < 15 {
            return false;
        }
        self.last_fetch
            .lock()
            .is_ok_and(|last| last.elapsed() >= Duration::from_secs(cfg.interval_secs))
    }

    /// Returns true when scheduled background fetch is enabled and interval has elapsed.
    pub fn take_scheduled_fetch_due(&self) -> bool {
        if !self.scheduled_fetch_due() {
            return false;
        }
        if let Ok(mut last) = self.last_fetch.lock() {
            *last = Instant::now();
        }
        true
    }

    /// True when the UI has background work to pick up (debounced watcher changes or a due
    /// scheduled fetch). Cheap enough to poll from a subscription without waking the UI.
    pub fn has_pending_work(&self) -> bool {
        self.has_watch_changes_ready() || self.scheduled_fetch_due()
    }

    pub fn trigger_remote_refresh_now(&self) {
        if let Ok(mut last) = self.last_fetch.lock() {
            *last = Instant::now();
        }
        self.events.publish(AppEvent::RemoteRefresh {
            running: true,
            updated_repos: 0,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchPathKind {
    /// Lock files, object database writes, gitignored build output... never affects status.
    Noise,
    /// Working-tree file or `.git/index` change: status must be reloaded.
    Worktree,
    /// Ref / HEAD / logs metadata change: graph & branch lists must be reloaded too.
    GitRefs,
}

fn build_root_ignore(root: &Path) -> Gitignore {
    let mut b = GitignoreBuilder::new(root);
    let _ = b.add(root.join(".gitignore"));
    let _ = b.add(root.join(".git").join("info").join("exclude"));
    b.build().unwrap_or_else(|_| Gitignore::empty())
}

fn is_root_ignore_file(root: &Path, p: &Path) -> bool {
    p == root.join(".gitignore") || p == root.join(".git").join("info").join("exclude")
}

fn classify_watch_path(root: &Path, p: &Path, ignores: &Gitignore) -> WatchPathKind {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.ends_with(".lock") || name.ends_with('~') || name.starts_with(".#") {
        return WatchPathKind::Noise;
    }
    let Ok(rel) = p.strip_prefix(root) else {
        return WatchPathKind::Worktree;
    };
    let mut comps = rel.components().filter_map(|c| c.as_os_str().to_str());
    match comps.next() {
        None => WatchPathKind::Worktree,
        Some(".git") => {
            if is_git_ref_or_meta_path(p) {
                return WatchPathKind::GitRefs;
            }
            // `.git/index` changes when the user stages/unstages from another tool; everything
            // else under `.git/` (objects, lfs cache, fsmonitor, gc logs, hooks...) is noise.
            if comps.next() == Some("index") && comps.next().is_none() {
                WatchPathKind::Worktree
            } else {
                WatchPathKind::Noise
            }
        }
        Some(_) => {
            if ignores
                .matched_path_or_any_parents(rel, p.is_dir())
                .is_ignore()
            {
                WatchPathKind::Noise
            } else {
                WatchPathKind::Worktree
            }
        }
    }
}

/// Returns `true` when `path` touches Git ref/history metadata inside `.git/` (such as `HEAD`,
/// `refs/*`, `packed-refs`, `logs/*`, `FETCH_HEAD`, `ORIG_HEAD`, `MERGE_HEAD`, `REBASE_HEAD`,
/// `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `COMMIT_EDITMSG`, or `worktrees/*`).
pub fn is_git_ref_or_meta_path(path: &Path) -> bool {
    let mut after_git = false;
    for comp in path.components() {
        let Some(name) = comp.as_os_str().to_str() else {
            continue;
        };
        if after_git {
            return matches!(
                name,
                "HEAD"
                    | "refs"
                    | "packed-refs"
                    | "logs"
                    | "FETCH_HEAD"
                    | "ORIG_HEAD"
                    | "MERGE_HEAD"
                    | "REBASE_HEAD"
                    | "CHERRY_PICK_HEAD"
                    | "REVERT_HEAD"
                    | "COMMIT_EDITMSG"
                    | "worktrees"
            );
        }
        if name == ".git" {
            after_git = true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_git_ref_and_meta_paths_cleanly() {
        assert!(is_git_ref_or_meta_path(Path::new("repo/.git/HEAD")));
        assert!(is_git_ref_or_meta_path(Path::new("repo/.git/refs/heads/main")));
        assert!(is_git_ref_or_meta_path(Path::new("repo/.git/refs/tags/v1.0.0")));
        assert!(is_git_ref_or_meta_path(Path::new("repo/.git/packed-refs")));
        assert!(is_git_ref_or_meta_path(Path::new("repo/.git/logs/HEAD")));
        assert!(is_git_ref_or_meta_path(Path::new("repo/.git/FETCH_HEAD")));

        // Index edits & regular working-tree files should NOT trigger full ref/graph reloads on every keystroke
        assert!(!is_git_ref_or_meta_path(Path::new("repo/.git/index")));
        assert!(!is_git_ref_or_meta_path(Path::new("repo/src/main.rs")));
        assert!(!is_git_ref_or_meta_path(Path::new("repo/refs/heads/main")));
    }

    #[test]
    fn classifies_watch_noise_and_gitignored_output() {
        let dir = std::env::temp_dir().join(format!("gitfleet_watch_cls_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".gitignore"), "target/\n*.log\n").unwrap();
        let gi = build_root_ignore(&dir);

        let k = |rel: &str| classify_watch_path(&dir, &dir.join(rel), &gi);
        assert_eq!(k("src/main.rs"), WatchPathKind::Worktree);
        assert_eq!(k(".git/index"), WatchPathKind::Worktree);
        assert_eq!(k(".git/index.lock"), WatchPathKind::Noise);
        assert_eq!(k(".git/objects/ab/cdef"), WatchPathKind::Noise);
        assert_eq!(k(".git/refs/heads/main"), WatchPathKind::GitRefs);
        assert_eq!(k("target/debug/app.exe"), WatchPathKind::Noise);
        assert_eq!(k("build.log"), WatchPathKind::Noise);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debounces_bursts_until_quiet() {
        let mut d = DirtyState::default();
        assert!(!d.is_ready());
        d.mark(false);
        assert!(!d.is_ready(), "fresh event must wait for the quiet period");
        d.last = Some(Instant::now() - WATCH_QUIET_PERIOD);
        assert!(d.is_ready());
        let mut d = DirtyState::default();
        d.mark(true);
        d.first = Some(Instant::now() - WATCH_MAX_DELAY);
        assert!(d.is_ready(), "continuous writes must still refresh after max delay");
    }
}
