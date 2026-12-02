//! Live progress for network Git operations (`push`, `fetch`, `pull`).
//!
//! When stdout/stderr are pipes, Git prints no progress at all. The runner therefore adds
//! `--progress` to these commands, streams stderr, and feeds each `\r`/`\n` segment into the
//! process-wide [`RemoteProgressHub`]. The UI polls [`remote_progress_version`] (cheap atomic) and
//! reads a [`RemoteProgressSnapshot`] only when something changed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

/// Which kind of network operation is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteOpKind {
    Push,
    Fetch,
    Pull,
}

impl RemoteOpKind {
    pub fn from_subcommand(sub: &str) -> Option<Self> {
        match sub {
            "push" => Some(Self::Push),
            "fetch" => Some(Self::Fetch),
            "pull" => Some(Self::Pull),
            _ => None,
        }
    }

    pub fn verb(self) -> &'static str {
        match self {
            Self::Push => "Pushing",
            Self::Fetch => "Fetching",
            Self::Pull => "Pulling",
        }
    }
}

/// Point-in-time view of the running network operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProgressSnapshot {
    pub kind: RemoteOpKind,
    /// Repository folder name.
    pub repo_name: String,
    /// Current Git stage, e.g. `"Writing objects"`; `"Connecting"` before any output.
    pub stage: String,
    /// Percentage of the current stage, when Git reports one.
    pub percent: Option<u8>,
    /// Counts / size / speed, e.g. `"9/20, 1.20 MiB | 600.00 KiB/s"`.
    pub detail: String,
    pub elapsed_secs: u64,
}

struct ActiveOp {
    id: u64,
    kind: RemoteOpKind,
    repo_name: String,
    stage: String,
    percent: Option<u8>,
    detail: String,
    started: Instant,
}

#[derive(Default)]
pub struct RemoteProgressHub {
    next_id: AtomicU64,
    version: AtomicU64,
    active: Mutex<Option<ActiveOp>>,
}

static HUB: LazyLock<RemoteProgressHub> = LazyLock::new(RemoteProgressHub::default);

/// Monotonic counter bumped on every progress change (start, update, finish).
pub fn remote_progress_version() -> u64 {
    HUB.version()
}

/// The running network operation, if any.
pub fn remote_progress_snapshot() -> Option<RemoteProgressSnapshot> {
    HUB.snapshot()
}

impl RemoteProgressHub {
    fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    fn snapshot(&self) -> Option<RemoteProgressSnapshot> {
        let guard = self.active.lock().ok()?;
        guard.as_ref().map(|op| RemoteProgressSnapshot {
            kind: op.kind,
            repo_name: op.repo_name.clone(),
            stage: op.stage.clone(),
            percent: op.percent,
            detail: op.detail.clone(),
            elapsed_secs: op.started.elapsed().as_secs(),
        })
    }
}

/// RAII registration of one running operation; clears the hub on drop (success, error or panic).
pub(crate) struct RemoteProgressGuard {
    hub: &'static RemoteProgressHub,
    id: u64,
}

impl RemoteProgressGuard {
    pub(crate) fn begin(kind: RemoteOpKind, repo_name: String) -> Self {
        Self::begin_on(&HUB, kind, repo_name)
    }

    fn begin_on(hub: &'static RemoteProgressHub, kind: RemoteOpKind, repo_name: String) -> Self {
        let id = hub.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut g) = hub.active.lock() {
            *g = Some(ActiveOp {
                id,
                kind,
                repo_name,
                stage: "Connecting".into(),
                percent: None,
                detail: String::new(),
                started: Instant::now(),
            });
        }
        hub.version.fetch_add(1, Ordering::Release);
        Self { hub, id }
    }

    /// Feeds one stderr segment (text between `\r` / `\n`).
    pub(crate) fn apply_segment(&self, segment: &str) {
        let Some(parsed) = parse_progress_segment(segment) else {
            return;
        };
        if let Ok(mut g) = self.hub.active.lock()
            && let Some(op) = g.as_mut()
            && op.id == self.id
        {
            if op.stage == parsed.stage && op.percent == parsed.percent && op.detail == parsed.detail
            {
                return;
            }
            op.stage = parsed.stage;
            op.percent = parsed.percent;
            op.detail = parsed.detail;
        } else {
            return;
        }
        self.hub.version.fetch_add(1, Ordering::Release);
    }
}

impl Drop for RemoteProgressGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.hub.active.lock()
            && g.as_ref().is_some_and(|op| op.id == self.id)
        {
            *g = None;
        }
        self.hub.version.fetch_add(1, Ordering::Release);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParsedProgress {
    pub(crate) stage: String,
    pub(crate) percent: Option<u8>,
    pub(crate) detail: String,
}

const PROGRESS_STAGES: &[&str] = &[
    "Enumerating objects",
    "Counting objects",
    "Delta compression",
    "Compressing objects",
    "Writing objects",
    "Receiving objects",
    "Resolving deltas",
    "Unpacking objects",
    "Updating files",
    "Checking connectivity",
    "Checking objects",
    "Finding sources",
];

/// Parses a Git progress segment such as
/// `"Writing objects:  45% (9/20), 1.20 MiB | 600.00 KiB/s"` or
/// `"remote: Resolving deltas: 100% (3/3), completed with 2 local objects."`.
pub(crate) fn parse_progress_segment(segment: &str) -> Option<ParsedProgress> {
    let line = segment.trim();
    let line = line.strip_prefix("remote:").map(str::trim).unwrap_or(line);
    let stage = PROGRESS_STAGES.iter().find(|s| line.starts_with(**s))?;
    let rest = line[stage.len()..].trim_start_matches(':').trim();
    let (percent, detail) = match rest.find('%') {
        Some(pct_end) => {
            let pct = rest[..pct_end].trim().parse::<u32>().ok().map(|v| v.min(100) as u8);
            (pct, rest[pct_end + 1..].trim())
        }
        None => (None, rest),
    };
    let detail = detail
        .trim_end_matches(", done.")
        .trim_end_matches(".")
        .trim_start_matches('(')
        .replacen(')', "", 1)
        .trim()
        .to_string();
    Some(ParsedProgress {
        stage: (*stage).to_string(),
        percent,
        detail,
    })
}

/// True for transient progress lines that must not end up in error messages / the command log.
pub(crate) fn is_progress_segment(segment: &str) -> bool {
    parse_progress_segment(segment).is_some()
        || segment.trim().starts_with("Total ")
        || segment.trim().starts_with("remote: Total ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_push_and_fetch_progress_lines() {
        assert_eq!(
            parse_progress_segment("Writing objects:  45% (9/20), 1.20 MiB | 600.00 KiB/s"),
            Some(ParsedProgress {
                stage: "Writing objects".into(),
                percent: Some(45),
                detail: "9/20, 1.20 MiB | 600.00 KiB/s".into(),
            })
        );
        assert_eq!(
            parse_progress_segment("Enumerating objects: 20, done."),
            Some(ParsedProgress {
                stage: "Enumerating objects".into(),
                percent: None,
                detail: "20".into(),
            })
        );
        let remote = parse_progress_segment(
            "remote: Resolving deltas: 100% (3/3), completed with 2 local objects.",
        )
        .unwrap();
        assert_eq!(remote.stage, "Resolving deltas");
        assert_eq!(remote.percent, Some(100));
        assert!(parse_progress_segment("To https://github.com/x/y.git").is_none());
        assert!(parse_progress_segment("   abc123..def456  main -> main").is_none());
        assert!(is_progress_segment("Total 5 (delta 2), reused 0 (delta 0), pack-reused 0"));
    }

    #[test]
    fn guard_tracks_and_clears_active_operation() {
        // Private hub: other tests run real pushes against the global one in parallel.
        let hub: &'static RemoteProgressHub = Box::leak(Box::default());
        let before = hub.version();
        {
            let g = RemoteProgressGuard::begin_on(hub, RemoteOpKind::Push, "demo".into());
            g.apply_segment("Compressing objects:  50% (1/2)");
            let snap = hub.snapshot().unwrap();
            assert_eq!(snap.kind, RemoteOpKind::Push);
            assert_eq!(snap.stage, "Compressing objects");
            assert_eq!(snap.percent, Some(50));
        }
        assert!(hub.snapshot().is_none());
        assert!(hub.version() > before);
    }
}
