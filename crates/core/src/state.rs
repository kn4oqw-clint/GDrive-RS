//! Persisted per-job runtime state (last success, last error, run history) and the
//! marker files that gate automatic runs.
//!
//! Both the GUI and the systemd hooks write this state, so every update happens under
//! an exclusive `flock` and files are replaced atomically.
//!
//! Markers: `<id>.paused` and `<id>.blocked` sit next to the state file. Generated
//! service units carry `ConditionPathExists=!` for both, so systemd itself skips runs
//! while a job is paused or blocked, even when the GUI is not running.

use std::collections::VecDeque;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::paths::{write_atomic, AppPaths};
use crate::rclone::RunKind;
use crate::runlog::Issue;

pub const HISTORY_LEN: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Failed,
    /// Another run of the job held the lock; nothing happened.
    Skipped,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub kind: RunKind,
    pub started: Option<DateTime<Local>>,
    pub finished: DateTime<Local>,
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub issue: Option<Issue>,
    pub copies: u32,
    pub deletes: u32,
    /// Where it was started from: "systemd", "app", "transient".
    pub origin: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockReason {
    /// New job: no resync has been done yet.
    NeedsBaseline,
    /// The filter rules changed; bisync requires a resync.
    FiltersChanged,
    /// `--max-delete` tripped; review a dry run, then force or re-baseline.
    TooManyDeletes,
    AccessCheckFailed,
    /// rclone reported a critical error requiring `--resync`.
    Critical,
    /// The local folder is on an rclone/FUSE mount; the job needs a real local folder.
    UnsafeLocalPath,
    /// Google's daily upload limit stopped the run. Automatic runs wait; once the
    /// limit resets, a reviewed re-sync continues (rclone needs one after the abort).
    UploadLimit,
}

impl BlockReason {
    pub fn from_issue(issue: &Issue) -> Option<Self> {
        match issue {
            Issue::TooManyDeletes(_) => Some(Self::TooManyDeletes),
            Issue::AccessCheckFailed(_) => Some(Self::AccessCheckFailed),
            Issue::FiltersChanged(_) => Some(Self::FiltersChanged),
            Issue::NeedsResync(_) => Some(Self::NeedsBaseline),
            Issue::Critical(_) => Some(Self::Critical),
            Issue::UnsafeLocalPath(_) => Some(Self::UnsafeLocalPath),
            Issue::UploadLimit(_) => Some(Self::UploadLimit),
            _ => None,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::NeedsBaseline => "First sync not done yet",
            Self::FiltersChanged => "What syncs changed: review needed",
            Self::TooManyDeletes => "Stopped: too many deletes",
            Self::AccessCheckFailed => "Stopped: access check failed",
            Self::Critical => "Stopped: rclone hit a serious error",
            Self::UnsafeLocalPath => "Stopped: local folder is not on a local disk",
            Self::UploadLimit => "Paused until tomorrow: Google\u{2019}s daily upload limit",
        }
    }

    /// What resolves the block: a forced run (deletes) or a reviewed resync (others).
    pub fn recovery_kind(self) -> RunKind {
        match self {
            Self::TooManyDeletes => RunKind::ForceDryRun,
            _ => RunKind::ResyncDryRun,
        }
    }

    /// Label of the button that starts `recovery_kind` (or, for an unsafe folder,
    /// opens the job editor).
    pub fn action_label(self) -> &'static str {
        match self {
            Self::TooManyDeletes => "Review Deletions\u{2026}",
            Self::UnsafeLocalPath => "Edit Job\u{2026}",
            _ => "Review and Re-sync\u{2026}",
        }
    }

    /// The reviewed run to offer when a plain dry run fails with `issue`.
    ///
    /// A dry run started from the app does not block the job (only unit runs do), so
    /// without this the user would see "too many deletes" and have no way to force
    /// until a scheduled run failed the same way.
    pub fn preview_follow_up(kind: RunKind, issue: &Issue) -> Option<(Self, RunKind)> {
        if kind != RunKind::DryRun {
            return None;
        }
        Self::from_issue(issue)
            .filter(|b| *b != Self::UnsafeLocalPath)
            .map(|b| (b, b.recovery_kind()))
    }

    pub fn advice(self) -> &'static str {
        match self {
            Self::NeedsBaseline => "Choose what syncs, then review a preview before the first sync starts.",
            Self::FiltersChanged => {
                "Both sides need a fresh check before syncing resumes. Review the preview, then re-sync both sides."
            }
            Self::TooManyDeletes => {
                "More files would be deleted than the deletion safety limit allows. Review the deletions; if they are intended, force the sync."
            }
            Self::AccessCheckFailed => {
                "The check file is missing on one side, which usually means a path is wrong or a drive is not mounted. Fix that, then re-sync both sides."
            }
            Self::Critical => "rclone stopped and can't continue on its own. Review a preview, then re-sync both sides.",
            Self::UnsafeLocalPath => {
                "The local folder is inside a mounted cloud or network filesystem, not on a local disk. Edit the job and choose a folder on a local disk; you review a preview before it syncs again."
            }
            Self::UploadLimit => {
                "Google allows about 750 GB of uploads a day. After the limit resets, review the preview and re-sync both sides; files already uploaded are not sent again."
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub reason: BlockReason,
    pub message: String,
    pub since: DateTime<Local>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobState {
    pub baseline_established: bool,
    pub last_success: Option<DateTime<Local>>,
    pub last_error: Option<String>,
    pub last_issue: Option<Issue>,
    pub consecutive_failures: u32,
    pub current_run_started: Option<DateTime<Local>>,
    pub current_run_kind: Option<RunKind>,
    pub history: VecDeque<RunRecord>,
}

impl JobState {
    pub fn last_run(&self) -> Option<&RunRecord> {
        self.history.back()
    }

    /// Fold a finished run into the state.
    pub fn record(&mut self, rec: RunRecord) {
        match rec.outcome {
            Outcome::Success if !rec.kind.is_dry_run() => {
                self.last_success = Some(rec.finished);
                self.last_error = None;
                self.last_issue = None;
                self.consecutive_failures = 0;
                if matches!(rec.kind, RunKind::Resync) {
                    self.baseline_established = true;
                }
            }
            Outcome::Failed if !rec.kind.is_dry_run() => {
                self.consecutive_failures += 1;
                self.last_error = rec
                    .issue
                    .as_ref()
                    .map(|i| format!("{}: {}", i.title(), i.message()));
                self.last_issue = rec.issue.clone();
            }
            _ => {}
        }
        if !rec.kind.is_dry_run() {
            self.current_run_started = None;
            self.current_run_kind = None;
        }
        self.history.push_back(rec);
        while self.history.len() > HISTORY_LEN {
            self.history.pop_front();
        }
    }
}

/// Reads and writes job state and markers.
#[derive(Debug, Clone)]
pub struct StateStore {
    paths: AppPaths,
}

impl StateStore {
    pub fn new(paths: &AppPaths) -> Self {
        Self {
            paths: paths.clone(),
        }
    }

    pub fn load(&self, job_id: &str) -> JobState {
        fs::read_to_string(self.paths.job_state_file(job_id))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// Read-modify-write under an exclusive lock.
    pub fn update<R>(&self, job_id: &str, f: impl FnOnce(&mut JobState) -> R) -> Result<R> {
        let _lock = FileLock::exclusive(
            &self
                .paths
                .job_state_file(job_id)
                .with_extension("json.lock"),
        )?;
        let mut st = self.load(job_id);
        let r = f(&mut st);
        let text = serde_json::to_string_pretty(&st)?;
        write_atomic(&self.paths.job_state_file(job_id), text.as_bytes(), 0o600)
            .with_context(|| format!("saving state for job {job_id}"))?;
        Ok(r)
    }

    pub fn block(&self, job_id: &str, reason: BlockReason, message: &str) -> Result<()> {
        let b = Block {
            reason,
            message: message.to_string(),
            since: Local::now(),
        };
        write_atomic(
            &self.paths.blocked_marker(job_id),
            serde_json::to_string_pretty(&b)?.as_bytes(),
            0o600,
        )
        .with_context(|| format!("blocking job {job_id}"))
    }

    pub fn blocked(&self, job_id: &str) -> Option<Block> {
        let p = self.paths.blocked_marker(job_id);
        let text = fs::read_to_string(&p).ok()?;
        Some(serde_json::from_str(&text).unwrap_or(Block {
            reason: BlockReason::Critical,
            message: "Blocked (marker file unreadable)".into(),
            since: Local::now(),
        }))
    }

    pub fn clear_block(&self, job_id: &str) -> Result<()> {
        remove_if_exists(&self.paths.blocked_marker(job_id))
    }

    pub fn set_paused(&self, job_id: &str, paused: bool) -> Result<()> {
        let p = self.paths.paused_marker(job_id);
        if paused {
            write_atomic(&p, Local::now().to_rfc3339().as_bytes(), 0o600)
                .context("writing pause marker")
        } else {
            remove_if_exists(&p)
        }
    }

    pub fn is_paused(&self, job_id: &str) -> bool {
        self.paths.paused_marker(job_id).exists()
    }

    /// Delete everything stored for a removed job (state, markers, lock, logs).
    pub fn purge(&self, job_id: &str) -> Result<()> {
        for p in [
            self.paths.job_state_file(job_id),
            self.paths
                .job_state_file(job_id)
                .with_extension("json.lock"),
            self.paths.blocked_marker(job_id),
            self.paths.paused_marker(job_id),
            self.paths.lock_file(job_id),
        ] {
            remove_if_exists(&p)?;
        }
        Ok(())
    }
}

fn remove_if_exists(p: &Path) -> Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", p.display()))
        }
        _ => Ok(()),
    }
}

/// An advisory `flock` held until dropped.
pub struct FileLock {
    file: fs::File,
}

impl FileLock {
    pub fn exclusive(path: &Path) -> Result<Self> {
        Self::open(path, libc::LOCK_EX).map(|l| l.expect("blocking lock always acquires"))
    }

    /// Non-blocking: `Ok(None)` if someone else holds it.
    pub fn try_exclusive(path: &Path) -> Result<Option<Self>> {
        Self::open(path, libc::LOCK_EX | libc::LOCK_NB)
    }

    fn open(path: &Path, op: i32) -> Result<Option<Self>> {
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("opening lock {}", path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
        if rc == 0 {
            Ok(Some(Self { file }))
        } else {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                Ok(None)
            } else {
                Err(err).with_context(|| format!("locking {}", path.display()))
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// True if some process holds the lock at `path` (it is probed, not kept).
pub fn is_locked(path: &Path) -> bool {
    matches!(FileLock::try_exclusive(path), Ok(None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_dry_run_offers_the_matching_review() {
        let deletes = Issue::TooManyDeletes("too many deletes (>50%, 231 of 234)".into());
        assert_eq!(
            BlockReason::preview_follow_up(RunKind::DryRun, &deletes),
            Some((BlockReason::TooManyDeletes, RunKind::ForceDryRun))
        );
        let critical = Issue::NeedsResync("cannot find prior Path1 or Path2 listings".into());
        assert_eq!(
            BlockReason::preview_follow_up(RunKind::DryRun, &critical),
            Some((BlockReason::NeedsBaseline, RunKind::ResyncDryRun))
        );
        // A failed force or re-baseline preview must not chain into another preview.
        assert_eq!(
            BlockReason::preview_follow_up(RunKind::ForceDryRun, &deletes),
            None
        );
        assert_eq!(
            BlockReason::preview_follow_up(RunKind::ResyncDryRun, &critical),
            None
        );
        // Not things a reviewed run can fix.
        let unsafe_path = Issue::UnsafeLocalPath("on an rclone mount".into());
        assert_eq!(
            BlockReason::preview_follow_up(RunKind::DryRun, &unsafe_path),
            None
        );
        assert_eq!(
            BlockReason::preview_follow_up(RunKind::DryRun, &Issue::Offline("dns".into())),
            None
        );
    }

    fn store() -> (tempfile::TempDir, StateStore, AppPaths) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_roots(&tmp.path().join("c"), &tmp.path().join("s"));
        paths.ensure().unwrap();
        (tmp, StateStore::new(&paths), paths)
    }

    fn rec(kind: RunKind, outcome: Outcome, issue: Option<Issue>) -> RunRecord {
        RunRecord {
            kind,
            started: None,
            finished: Local::now(),
            outcome,
            exit_code: Some(0),
            issue,
            copies: 0,
            deletes: 0,
            origin: "test".into(),
        }
    }

    #[test]
    fn success_resets_failures_and_resync_sets_baseline() {
        let mut s = JobState::default();
        s.record(rec(
            RunKind::Sync,
            Outcome::Failed,
            Some(Issue::Offline("x".into())),
        ));
        s.record(rec(
            RunKind::Sync,
            Outcome::Failed,
            Some(Issue::Offline("x".into())),
        ));
        assert_eq!(s.consecutive_failures, 2);
        assert!(s.last_error.as_deref().unwrap().starts_with("Offline"));
        s.record(rec(RunKind::ResyncDryRun, Outcome::Success, None));
        assert!(
            !s.baseline_established,
            "dry runs never establish a baseline"
        );
        assert_eq!(s.consecutive_failures, 2, "dry runs do not reset failures");
        s.record(rec(RunKind::Resync, Outcome::Success, None));
        assert!(s.baseline_established);
        assert_eq!(s.consecutive_failures, 0);
        assert!(s.last_success.is_some());
        assert_eq!(s.history.len(), 4);
    }

    #[test]
    fn history_is_bounded() {
        let mut s = JobState::default();
        for _ in 0..(HISTORY_LEN + 10) {
            s.record(rec(RunKind::Sync, Outcome::Success, None));
        }
        assert_eq!(s.history.len(), HISTORY_LEN);
    }

    #[test]
    fn store_update_and_markers() {
        let (_t, store, paths) = store();
        store
            .update("j", |s| s.baseline_established = true)
            .unwrap();
        assert!(store.load("j").baseline_established);
        assert!(store.blocked("j").is_none());
        store
            .block("j", BlockReason::TooManyDeletes, "7 of 9")
            .unwrap();
        let b = store.blocked("j").unwrap();
        assert_eq!(b.reason, BlockReason::TooManyDeletes);
        assert!(paths.blocked_marker("j").exists());
        store.clear_block("j").unwrap();
        store.clear_block("j").unwrap();
        assert!(store.blocked("j").is_none());
        store.set_paused("j", true).unwrap();
        assert!(store.is_paused("j"));
        store.set_paused("j", false).unwrap();
        assert!(!store.is_paused("j"));
        store.purge("j").unwrap();
        assert!(!paths.job_state_file("j").exists());
    }

    #[test]
    fn file_lock_is_exclusive() {
        let (t, _s, _p) = store();
        let path = t.path().join("x.lock");
        let held = FileLock::try_exclusive(&path).unwrap();
        assert!(held.is_some());
        assert!(is_locked(&path));
        drop(held);
        assert!(!is_locked(&path));
    }

    #[test]
    fn block_reasons_from_issues() {
        assert_eq!(
            BlockReason::from_issue(&Issue::TooManyDeletes("".into())),
            Some(BlockReason::TooManyDeletes)
        );
        assert_eq!(BlockReason::from_issue(&Issue::Offline("".into())), None);
        assert_eq!(
            BlockReason::TooManyDeletes.recovery_kind(),
            RunKind::ForceDryRun
        );
        assert_eq!(
            BlockReason::FiltersChanged.recovery_kind(),
            RunKind::ResyncDryRun
        );
    }
}
