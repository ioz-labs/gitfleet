use chrono::Utc;
use gitfleet_core::{AppError, AppEvent, AppResult, CommandLogEntry, CommandLogStore, EventBus};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;
use crate::progress::{RemoteOpKind, RemoteProgressGuard, is_progress_segment};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

#[cfg(target_os = "windows")]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct GitOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

pub(crate) fn format_command_arg(arg: &str) -> String {
    if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

/// Returns the Git subcommand in `args`, skipping global options such as `-c key=val` / `-C dir`.
pub(crate) fn git_subcommand<'a>(args: &[&'a str]) -> Option<&'a str> {
    git_subcommand_index(args).map(|i| args[i])
}

fn git_subcommand_index(args: &[&str]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" => i += 2,
            a if a.starts_with('-') => i += 1,
            _ => return Some(i),
        }
    }
    None
}

/// Read-only commands that may opportunistically rewrite `.git/index` (stat refresh). Running them
/// with `GIT_OPTIONAL_LOCKS=0` keeps them strictly read-only, so a background status poll never
/// touches `.git/index` and therefore never re-triggers the repository file watcher (feedback loop),
/// and never contends for `index.lock` with the user's own Git commands in a terminal.
fn is_read_only_refreshing_command(sub: Option<&str>) -> bool {
    matches!(
        sub,
        Some("status" | "diff" | "diff-files" | "diff-index" | "describe" | "ls-files")
    )
}

pub async fn run_git(
    repo_path: &Path,
    args: &[&str],
    log_store: Option<&Arc<CommandLogStore>>,
    events: Option<&EventBus>,
    record_in_log: bool,
) -> AppResult<GitOutput> {
    run_git_with_stdin(repo_path, args, None, log_store, events, record_in_log).await
}

pub async fn run_git_with_stdin(
    repo_path: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    log_store: Option<&Arc<CommandLogStore>>,
    events: Option<&EventBus>,
    record_in_log: bool,
) -> AppResult<GitOutput> {
    run_git_full(
        repo_path,
        args,
        stdin_bytes,
        &[],
        log_store,
        events,
        record_in_log,
    )
    .await
}

pub async fn run_git_with_envs(
    repo_path: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    log_store: Option<&Arc<CommandLogStore>>,
    events: Option<&EventBus>,
    record_in_log: bool,
) -> AppResult<GitOutput> {
    run_git_full(repo_path, args, None, envs, log_store, events, record_in_log).await
}

async fn run_git_full(
    repo_path: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    extra_envs: &[(&str, &str)],
    log_store: Option<&Arc<CommandLogStore>>,
    events: Option<&EventBus>,
    record_in_log: bool,
) -> AppResult<GitOutput> {
    let start = Instant::now();
    // User-initiated network operations report live progress: Git prints none when stderr is a
    // pipe unless `--progress` is passed, so add it and stream stderr into the progress hub.
    let sub_idx = git_subcommand_index(args);
    let remote_kind = sub_idx
        .filter(|_| record_in_log)
        .and_then(|i| RemoteOpKind::from_subcommand(args[i]));
    let mut effective_args: Vec<&str> = args.to_vec();
    if remote_kind.is_some()
        && let Some(i) = sub_idx
        && !args.contains(&"--progress")
    {
        effective_args.insert(i + 1, "--progress");
    }
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_path).args(&effective_args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("LC_MESSAGES", "C");
    if is_read_only_refreshing_command(git_subcommand(args)) {
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
    }
    for &(k, v) in extra_envs {
        cmd.env(k, v);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    }

    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::Git(format!("Failed to execute git: {e}")))?;

    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin
            .write_all(bytes)
            .await
            .map_err(|e| AppError::Git(format!("Failed writing stdin to git: {e}")))?;
    }

    let (exit_code, stdout, stderr) = if let Some(kind) = remote_kind {
        let repo_name = repo_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let guard = RemoteProgressGuard::begin(kind, repo_name);
        let stdout_task = child.stdout.take().map(|mut out| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let _ = out.read_to_end(&mut buf).await;
                buf
            })
        });
        let kept_stderr = match child.stderr.take() {
            Some(mut err) => stream_progress_stderr(&mut err, &guard).await,
            None => String::new(),
        };
        let status = child
            .wait()
            .await
            .map_err(|e| AppError::Git(format!("Failed waiting for git: {e}")))?;
        let stdout_bytes = match stdout_task {
            Some(t) => t.await.unwrap_or_default(),
            None => Vec::new(),
        };
        drop(guard);
        (
            status.code().unwrap_or(-1),
            String::from_utf8_lossy(&stdout_bytes).into_owned(),
            kept_stderr,
        )
    } else {
        let output = child
            .wait_with_output()
            .await
            .map_err(|e| AppError::Git(format!("Failed waiting for git: {e}")))?;
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };

    let duration_ms = start.elapsed().as_millis() as u64;

    if record_in_log {
        let entry = CommandLogEntry {
            id: format!("{}", Utc::now().timestamp_nanos_opt().unwrap_or_default()),
            timestamp: Utc::now(),
            repo_path: Some(repo_path.display().to_string()),
            command: format!(
                "git {}",
                args.iter()
                    .map(|a| format_command_arg(a))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            exit_code: Some(exit_code),
            duration_ms,
            stdout_preview: if stdout.trim().is_empty() {
                None
            } else {
                Some(stdout.trim().chars().take(1600).collect())
            },
            stderr_preview: if stderr.trim().is_empty() {
                None
            } else {
                Some(stderr.trim().chars().take(1600).collect())
            },
        };
        if let Some(store) = log_store {
            store.push(entry.clone());
        }
        if let Some(bus) = events {
            bus.publish(AppEvent::CommandLogAppended(entry));
        }
    }

    Ok(GitOutput {
        stdout,
        stderr,
        exit_code,
    })
}

/// Reads `--progress` stderr incrementally: every `\r` / `\n` segment updates the progress hub;
/// only real (non-progress) lines are kept for error messages and the command log.
async fn stream_progress_stderr<R: tokio::io::AsyncRead + Unpin>(
    err: &mut R,
    guard: &RemoteProgressGuard,
) -> String {
    let mut kept = String::new();
    let mut pending: Vec<u8> = Vec::with_capacity(256);
    let mut buf = [0u8; 1024];
    let flush = |seg: &[u8], kept: &mut String, newline: bool| {
        if seg.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(seg);
        guard.apply_segment(&text);
        if newline && !is_progress_segment(&text) {
            kept.push_str(text.trim_end());
            kept.push('\n');
        }
    };
    loop {
        match err.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\r' || b == b'\n' {
                        flush(&pending, &mut kept, b == b'\n');
                        pending.clear();
                    } else {
                        pending.push(b);
                    }
                }
            }
        }
    }
    flush(&pending, &mut kept, true);
    kept
}

pub async fn run_git_ok(
    repo_path: &Path,
    args: &[&str],
    log_store: Option<&Arc<CommandLogStore>>,
    events: Option<&EventBus>,
    record_in_log: bool,
) -> AppResult<String> {
    let out = run_git(repo_path, args, log_store, events, record_in_log).await?;
    if out.exit_code != 0 {
        let msg = if out.stderr.trim().is_empty() {
            out.stdout.trim().to_string()
        } else {
            out.stderr.trim().to_string()
        };
        return Err(AppError::Git(msg));
    }
    Ok(out.stdout)
}

/// Runs `git` and returns the raw unmodified `stdout` bytes (safe for binary blobs such as
/// PNG/JPEG/WebP/SVG images and exact CSV byte contents).
pub async fn run_git_bytes(repo_path: &Path, args: &[&str]) -> AppResult<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_path).args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("LC_MESSAGES", "C");
    if is_read_only_refreshing_command(git_subcommand(args)) {
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .await
        .map_err(|e| AppError::Git(format!("Failed to execute git: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(AppError::Git(if stderr.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            stderr
        }));
    }

    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_subcommand_after_global_options() {
        assert_eq!(
            git_subcommand(&["-c", "core.quotePath=false", "status", "--porcelain=v2"]),
            Some("status")
        );
        assert_eq!(git_subcommand(&["--no-pager", "log", "-1"]), Some("log"));
        assert_eq!(git_subcommand(&["-C", "repo", "diff"]), Some("diff"));
        assert_eq!(git_subcommand(&["--version"]), None);
        assert!(is_read_only_refreshing_command(Some("status")));
        assert!(!is_read_only_refreshing_command(Some("add")));
    }
}
