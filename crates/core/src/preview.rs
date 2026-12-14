//! Pure bookkeeping for background previews (dry runs) and the per-job state the
//! sidebar, overview and job page show. The app owns the running previews; this
//! module decides which result is still valid, how long to wait when another run
//! holds the job's lock, and how to put a plan and a set of jobs into plain words.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::time::Duration;

use crate::config::Job;
use crate::rclone::RunKind;
use crate::runlog::{PlannedAction, PlannedChange};
use crate::status::{JobStatus, JobView};

/// Waits before retrying a preview whose job lock was held by another run. After the
/// last one the preview gives up and says so, instead of retrying forever.
pub const LOCK_BACKOFF_SECS: [u64; 3] = [5, 15, 60];

/// Delay before lock retry number `attempt` (0-based), or None to give up.
pub fn lock_retry_delay(attempt: usize) -> Option<Duration> {
    LOCK_BACKOFF_SECS
        .get(attempt)
        .map(|s| Duration::from_secs(*s))
}

/// Fingerprint of every job input that changes what a preview would plan: paths,
/// filter rules and the rclone options that reach bisync. A preview result is only
/// valid while the job still has the revision it was computed for.
pub fn input_revision(job: &Job) -> u64 {
    let mut h = DefaultHasher::new();
    job.id.hash(&mut h);
    job.remote.hash(&mut h);
    job.remote_path.hash(&mut h);
    job.local_path.hash(&mut h);
    format!("{:?}", job.filter_mode).hash(&mut h);
    format!("{:?}", job.rules).hash(&mut h);
    job.check_filename.hash(&mut h);
    job.max_delete_percent.hash(&mut h);
    job.bwlimit.hash(&mut h);
    job.extra_flags.hash(&mut h);
    h.finish()
}

/// One step of a preview. Re-baseline previews run all three, others only Compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewPhase {
    Queued,
    CheckFiles,
    NewerOnDrive,
    Compare,
}

impl PreviewPhase {
    /// Plain description for the task strip and the review window.
    pub fn label(self) -> &'static str {
        match self {
            PreviewPhase::Queued => "Waiting to start",
            PreviewPhase::CheckFiles => "Preparing both sides",
            PreviewPhase::NewerOnDrive => "Looking for newer files on Google Drive",
            PreviewPhase::Compare => "Checking both sides",
        }
    }

    /// (step, total) for this phase in a preview of `kind`, when known.
    pub fn step(self, kind: RunKind) -> Option<(u8, u8)> {
        let rebaseline = kind == RunKind::ResyncDryRun;
        match (self, rebaseline) {
            (PreviewPhase::Queued, _) => None,
            (PreviewPhase::CheckFiles, true) => Some((1, 3)),
            (PreviewPhase::NewerOnDrive, true) => Some((2, 3)),
            (PreviewPhase::Compare, true) => Some((3, 3)),
            (PreviewPhase::Compare, false) => Some((1, 1)),
            _ => None,
        }
    }

    /// "Checking both sides (step 3 of 3)", or just the label for one-step previews.
    pub fn describe(self, kind: RunKind) -> String {
        match self.step(kind) {
            Some((n, total)) if total > 1 => format!("{} (step {n} of {total})", self.label()),
            _ => self.label().to_string(),
        }
    }
}

/// Plain counts for a finished preview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanSummary {
    pub uploads: usize,
    pub downloads: usize,
    pub deletes_on_drive: usize,
    pub deletes_local: usize,
    /// Downloads that replace an existing, older local file. The re-baseline moves
    /// those local copies to the backup folder first. Counted from the disk, never guessed.
    pub replaced_local: usize,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl PlanSummary {
    /// Count a plan. `newer_on_drive` is the re-baseline's first step (empty for other
    /// previews); `local_root` is checked to see which of those replace a local file.
    pub fn from_plan(
        changes: &[PlannedChange],
        newer_on_drive: &[String],
        local_root: &Path,
    ) -> Self {
        let count = |a: PlannedAction| changes.iter().filter(|c| c.action == a).count();
        PlanSummary {
            uploads: count(PlannedAction::CopyToRemote),
            downloads: count(PlannedAction::CopyToLocal),
            deletes_on_drive: count(PlannedAction::DeleteRemote),
            deletes_local: count(PlannedAction::DeleteLocal),
            replaced_local: newer_on_drive
                .iter()
                .filter(|p| local_root.join(p).is_file())
                .count(),
        }
    }

    pub fn deletes(&self) -> usize {
        self.deletes_on_drive + self.deletes_local
    }

    pub fn is_empty(&self) -> bool {
        self.uploads + self.downloads + self.deletes() == 0
    }

    /// "12 files will upload, 3 will download, 0 will be deleted." Zeroes are stated,
    /// because a verified zero is information.
    pub fn sentence(&self) -> String {
        if self.is_empty() {
            return "No changes needed: both sides already match.".into();
        }
        let mut s = format!(
            "{} will upload, {} will download, {} will be deleted.",
            plural(self.uploads, "file", "files"),
            self.downloads,
            self.deletes()
        );
        if self.replaced_local > 0 {
            s.push_str(&format!(
                " {} newer on Google Drive will replace older local copies, which are moved to a backup folder first.",
                plural(self.replaced_local, "file", "files")
            ));
        }
        s
    }

    /// Risk called out above the counts, if any.
    pub fn risk(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.deletes_local > 0 {
            parts.push(format!(
                "{} will be deleted from this computer",
                plural(self.deletes_local, "file", "files")
            ));
        }
        if self.deletes_on_drive > 0 {
            parts.push(format!(
                "{} will be deleted from Google Drive",
                plural(self.deletes_on_drive, "file", "files")
            ));
        }
        if parts.is_empty() {
            return None;
        }
        Some(format!(
            "{}. Check the file list before you continue.",
            capitalize(&parts.join(" and "))
        ))
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// What the sidebar, overview and job page show for one job, from a single snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DisplayState {
    Checking,
    UpToDate,
    /// Idle and unblocked, but no successful sync recorded yet.
    NotSynced,
    Syncing,
    Previewing,
    ReviewNeeded,
    Error,
    Paused,
    /// Waiting for Google's daily upload limit to reset.
    UploadLimit,
}

impl DisplayState {
    pub fn label(self) -> &'static str {
        match self {
            DisplayState::Checking => "Checking…",
            DisplayState::UpToDate => "Up to date",
            DisplayState::NotSynced => "Not synced yet",
            DisplayState::Syncing => "Syncing",
            DisplayState::Previewing => "Previewing…",
            DisplayState::ReviewNeeded => "Review needed",
            DisplayState::Error => "Error",
            DisplayState::Paused => "Paused",
            DisplayState::UploadLimit => "Paused until tomorrow",
        }
    }

    pub fn icon_name(self) -> &'static str {
        match self {
            DisplayState::Checking => "content-loading-symbolic",
            DisplayState::UpToDate => "object-select-symbolic",
            DisplayState::NotSynced => "content-loading-symbolic",
            DisplayState::Syncing => "view-refresh-symbolic",
            // Shown as a spinner; the icon is a fallback.
            DisplayState::Previewing => "content-loading-symbolic",
            DisplayState::ReviewNeeded => "dialog-warning-symbolic",
            DisplayState::Error => "dialog-error-symbolic",
            DisplayState::Paused | DisplayState::UploadLimit => "media-playback-pause-symbolic",
        }
    }

    /// CSS class used for the status symbol color (the icon shape differs too).
    pub fn css_class(self) -> &'static str {
        match self {
            DisplayState::UpToDate => "state-ok",
            DisplayState::Syncing | DisplayState::Previewing => "state-active",
            DisplayState::ReviewNeeded => "state-warning",
            DisplayState::Error => "state-error",
            DisplayState::Checking
            | DisplayState::NotSynced
            | DisplayState::Paused
            | DisplayState::UploadLimit => "state-neutral",
        }
    }

    pub fn needs_attention(self) -> bool {
        matches!(self, DisplayState::ReviewNeeded | DisplayState::Error)
    }
}

/// State of a job: active work wins over a prior block (an initial sync or re-baseline
/// is what lifts it), then a running preview, then the block, errors and pause.
pub fn display_state(view: Option<&JobView>, previewing: bool) -> DisplayState {
    let Some(v) = view else {
        return if previewing {
            DisplayState::Previewing
        } else {
            DisplayState::Checking
        };
    };
    if v.running {
        return DisplayState::Syncing;
    }
    if previewing {
        return DisplayState::Previewing;
    }
    if v.status == JobStatus::UploadLimit {
        return DisplayState::UploadLimit;
    }
    if v.block.is_some() || v.status == JobStatus::Blocked {
        return DisplayState::ReviewNeeded;
    }
    match v.status {
        JobStatus::Paused => DisplayState::Paused,
        JobStatus::UploadLimit => DisplayState::UploadLimit,
        JobStatus::Error | JobStatus::AuthExpired | JobStatus::Offline | JobStatus::Retrying => {
            DisplayState::Error
        }
        JobStatus::Syncing => DisplayState::Syncing,
        JobStatus::Idle | JobStatus::Blocked if v.last_success.is_some() => DisplayState::UpToDate,
        JobStatus::Idle | JobStatus::Blocked => DisplayState::NotSynced,
    }
}

/// Headline and subline for the overview, e.g. ("Syncing 2 folders",
/// "1 preview running · 2 folders need attention"). Each job counts once.
pub fn rollup(states: &[DisplayState]) -> (String, String) {
    let n = |s: DisplayState| states.iter().filter(|x| **x == s).count();
    let total = states.len();
    let syncing = n(DisplayState::Syncing);
    let previews = n(DisplayState::Previewing);
    let attention = states.iter().filter(|s| s.needs_attention()).count();
    let paused = n(DisplayState::Paused) + n(DisplayState::UploadLimit);
    let checking = n(DisplayState::Checking);
    let folders = |k: usize| plural(k, "folder", "folders");

    if total == 0 {
        return (
            "No sync folders yet".into(),
            "Add a folder to start syncing.".into(),
        );
    }
    let mut extras = Vec::new();
    if previews > 0 && syncing > 0 {
        extras.push(plural(previews, "preview running", "previews running"));
    }
    if attention > 0 {
        extras.push(format!(
            "{} {}",
            folders(attention),
            if attention == 1 {
                "needs attention"
            } else {
                "need attention"
            }
        ));
    }
    if paused > 0 {
        extras.push(format!("{} paused", folders(paused)));
    }
    let headline = if syncing > 0 {
        format!("Syncing {}", folders(syncing))
    } else if checking == total {
        "Checking…".into()
    } else if attention > 0 {
        extras.retain(|e| !e.contains("attention"));
        format!(
            "{} {}",
            folders(attention),
            if attention == 1 {
                "needs attention"
            } else {
                "need attention"
            }
        )
    } else if previews > 0 {
        format!("Previewing {}", folders(previews))
    } else if paused > 0 {
        extras.retain(|e| !e.contains("paused"));
        if paused == total {
            "All folders paused".into()
        } else {
            format!("{} paused", folders(paused))
        }
    } else if n(DisplayState::UpToDate) == total {
        "All folders up to date".into()
    } else {
        format!(
            "{} up to date",
            plural(n(DisplayState::UpToDate), "folder", "folders")
        )
    };
    if previews > 0 && syncing == 0 && !headline.starts_with("Previewing") {
        extras.insert(0, plural(previews, "preview running", "previews running"));
    }
    (headline, extras.join(" · "))
}

/// What a job's state allows right now. The job header, its overflow menu and the
/// overview row menu all read the same gates, so they never disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobGates {
    /// Sync Now, or the reason it is unavailable.
    pub sync_now: Result<(), &'static str>,
    pub preview: bool,
    pub cancel_preview: bool,
    /// Show Pause (not paused) or Resume (paused).
    pub pause: bool,
    pub resume: bool,
    pub stop: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GateInput {
    /// The job's status has been read at least once.
    pub known: bool,
    pub running: bool,
    pub previewing: bool,
    pub paused: bool,
    /// A review is pending (the blocked marker). Pause and resume never clear it.
    pub blocked: bool,
}

pub fn job_gates(i: GateInput) -> JobGates {
    let sync_now = if !i.known {
        Err("Checking this folder\u{2026}")
    } else if i.running {
        Err("A sync is already running")
    } else if i.previewing && i.blocked {
        Err("Review the changes when the preview finishes.")
    } else if i.previewing {
        Err("A preview is running. Sync when it finishes.")
    } else if i.blocked {
        Err("Review the changes before this folder can sync")
    } else if i.paused {
        Err("This folder is paused. Resume it to sync.")
    } else {
        Ok(())
    };
    JobGates {
        sync_now,
        preview: !i.running,
        cancel_preview: i.previewing,
        pause: !i.paused,
        resume: i.paused,
        stop: i.running,
    }
}

/// The one inline action an overview row offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    None,
    /// Open the running preview.
    OpenPreview,
    /// A pending review: open a valid result or prepare a fresh preview.
    Review,
    /// A transient failure: run again (still subject to every gate).
    Retry,
    /// The account's authorization expired.
    Reconnect,
}

impl RowAction {
    pub fn label(self) -> &'static str {
        match self {
            RowAction::None => "",
            RowAction::OpenPreview => "View",
            RowAction::Review => "Review",
            RowAction::Retry => "Retry",
            RowAction::Reconnect => "Reconnect",
        }
    }
}

/// A pending review always wins over Retry, so a blocked job never becomes an
/// ordinary runnable one through a retry, whatever its last error or pause state.
pub fn row_action(view: Option<&JobView>, previewing: bool, preview_ready: bool) -> RowAction {
    let Some(v) = view else {
        return if previewing {
            RowAction::OpenPreview
        } else {
            RowAction::None
        };
    };
    if v.running {
        return RowAction::None;
    }
    if previewing {
        return RowAction::OpenPreview;
    }
    if v.block.is_some() || v.status == JobStatus::Blocked || preview_ready {
        return RowAction::Review;
    }
    match v.status {
        JobStatus::AuthExpired => RowAction::Reconnect,
        JobStatus::Offline | JobStatus::Retrying | JobStatus::Error => RowAction::Retry,
        _ => RowAction::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Block, BlockReason};
    use chrono::Local;

    fn job() -> Job {
        Job {
            id: "docs".into(),
            remote: "gdrive".into(),
            remote_path: "Docs".into(),
            local_path: "/home/u/Docs".into(),
            ..Job::default()
        }
    }

    #[test]
    fn backoff_is_5_15_60_then_gives_up() {
        assert_eq!(lock_retry_delay(0), Some(Duration::from_secs(5)));
        assert_eq!(lock_retry_delay(1), Some(Duration::from_secs(15)));
        assert_eq!(lock_retry_delay(2), Some(Duration::from_secs(60)));
        assert_eq!(lock_retry_delay(3), None);
    }

    #[test]
    fn revision_changes_with_paths_and_rules_only() {
        let a = job();
        let base = input_revision(&a);
        let mut renamed = a.clone();
        renamed.display_name = "My docs".into();
        renamed.interval_minutes += 5;
        assert_eq!(
            input_revision(&renamed),
            base,
            "cosmetic and schedule edits keep results valid"
        );
        let mut moved = a.clone();
        moved.local_path = "/home/u/Other".into();
        assert_ne!(input_revision(&moved), base);
        let mut remote = a.clone();
        remote.remote_path = "Docs2".into();
        assert_ne!(input_revision(&remote), base);
        let mut filtered = a.clone();
        filtered
            .rules
            .push(crate::filters::FilterRule::exclude_file("tmp"));
        assert_ne!(input_revision(&filtered), base);
        let mut limit = a;
        limit.max_delete_percent = 1;
        assert_ne!(input_revision(&limit), base);
    }

    #[test]
    fn phases_describe_steps() {
        assert_eq!(
            PreviewPhase::NewerOnDrive.describe(RunKind::ResyncDryRun),
            "Looking for newer files on Google Drive (step 2 of 3)"
        );
        assert_eq!(
            PreviewPhase::Compare.describe(RunKind::DryRun),
            "Checking both sides"
        );
        assert_eq!(PreviewPhase::Queued.step(RunKind::DryRun), None);
    }

    fn change(action: PlannedAction, path: &str) -> PlannedChange {
        PlannedChange {
            action,
            path: path.into(),
        }
    }

    #[test]
    fn summary_counts_and_states_zeroes() {
        let dir = std::env::temp_dir().join(format!("gdrs-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("old.txt"), "x").unwrap();
        let plan = vec![
            change(PlannedAction::CopyToRemote, "a"),
            change(PlannedAction::CopyToRemote, "b"),
            change(PlannedAction::CopyToLocal, "old.txt"),
            change(PlannedAction::CopyToLocal, "new.txt"),
        ];
        let newer = vec!["old.txt".to_string(), "new.txt".to_string()];
        let s = PlanSummary::from_plan(&plan, &newer, &dir);
        assert_eq!(
            (s.uploads, s.downloads, s.deletes(), s.replaced_local),
            (2, 2, 0, 1)
        );
        assert_eq!(
            s.sentence(),
            "2 files will upload, 2 will download, 0 will be deleted. 1 file newer on Google Drive will replace older local copies, which are moved to a backup folder first."
        );
        assert_eq!(s.risk(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn summary_calls_out_deletes() {
        let plan = vec![
            change(PlannedAction::DeleteRemote, "x"),
            change(PlannedAction::DeleteLocal, "y"),
            change(PlannedAction::DeleteLocal, "z"),
        ];
        let s = PlanSummary::from_plan(&plan, &[], Path::new("/nonexistent"));
        assert_eq!(
            s.risk().unwrap(),
            "2 files will be deleted from this computer and 1 file will be deleted from Google Drive. Check the file list before you continue."
        );
        assert!(PlanSummary::default()
            .sentence()
            .starts_with("No changes needed"));
    }

    fn view(status: JobStatus) -> JobView {
        JobView {
            job_id: "docs".into(),
            status,
            headline: String::new(),
            detail: String::new(),
            running: false,
            stalled: false,
            next_run: None,
            last_success: Some(Local::now()),
            timer_enabled: true,
            block: None,
            stats: None,
            transferred: Vec::new(),
            log_tail: Vec::new(),
            errors: 0,
            state: Default::default(),
        }
    }

    #[test]
    fn active_work_wins_over_block() {
        let mut v = view(JobStatus::Blocked);
        v.block = Some(Block {
            reason: BlockReason::NeedsBaseline,
            message: String::new(),
            since: Local::now(),
        });
        assert_eq!(display_state(Some(&v), false), DisplayState::ReviewNeeded);
        assert_eq!(display_state(Some(&v), true), DisplayState::Previewing);
        v.running = true;
        assert_eq!(display_state(Some(&v), true), DisplayState::Syncing);
        v.running = false;
        assert_eq!(
            display_state(Some(&v), false),
            DisplayState::ReviewNeeded,
            "block comes back after the run"
        );
    }

    #[test]
    fn idle_without_success_is_not_up_to_date() {
        let mut v = view(JobStatus::Idle);
        assert_eq!(display_state(Some(&v), false), DisplayState::UpToDate);
        v.last_success = None;
        assert_eq!(display_state(Some(&v), false), DisplayState::NotSynced);
        assert_eq!(
            display_state(Some(&view(JobStatus::Offline)), false),
            DisplayState::Error
        );
        assert_eq!(
            display_state(Some(&view(JobStatus::Paused)), false),
            DisplayState::Paused
        );
        assert_eq!(display_state(None, false), DisplayState::Checking);
    }

    #[test]
    fn rollup_matches_reference_overview() {
        use DisplayState::*;
        let states = [
            ReviewNeeded,
            Syncing,
            Syncing,
            Previewing,
            Error,
            Paused,
            UpToDate,
        ];
        let (h, s) = rollup(&states);
        assert_eq!(h, "Syncing 2 folders");
        assert_eq!(
            s,
            "1 preview running · 2 folders need attention · 1 folder paused"
        );
    }

    #[test]
    fn rollup_priorities_and_singulars() {
        use DisplayState::*;
        assert_eq!(rollup(&[]).0, "No sync folders yet");
        assert_eq!(
            rollup(&[UpToDate, UpToDate]),
            ("All folders up to date".into(), String::new())
        );
        assert_eq!(
            rollup(&[Error, UpToDate]),
            ("1 folder needs attention".into(), String::new())
        );
        assert_eq!(
            rollup(&[Previewing, UpToDate, Paused]),
            ("Previewing 1 folder".into(), "1 folder paused".into())
        );
        assert_eq!(rollup(&[Paused, Paused]).0, "All folders paused");
        assert_eq!(
            rollup(&[Paused, UpToDate]),
            ("1 folder paused".into(), String::new()),
            "never claims everything is current when one is paused"
        );
        assert_eq!(rollup(&[Checking]).0, "Checking…");
        assert_eq!(
            rollup(&[ReviewNeeded, Previewing]),
            (
                "1 folder needs attention".into(),
                "1 preview running".into()
            )
        );
    }

    #[test]
    fn gates_keep_reviews_and_pauses_apart() {
        let base = GateInput {
            known: true,
            ..Default::default()
        };
        assert_eq!(job_gates(base).sync_now, Ok(()));
        let blocked_paused = job_gates(GateInput {
            blocked: true,
            paused: true,
            ..base
        });
        assert!(blocked_paused.sync_now.unwrap_err().contains("Review"));
        assert!(blocked_paused.resume && !blocked_paused.pause);
        // Resuming leaves the block in place, so Sync Now stays unavailable.
        let resumed = job_gates(GateInput {
            blocked: true,
            ..base
        });
        assert!(resumed.sync_now.is_err());
        let running = job_gates(GateInput {
            running: true,
            ..base
        });
        assert!(running.stop && !running.preview && running.sync_now.is_err());
        let previewing = job_gates(GateInput {
            previewing: true,
            ..base
        });
        assert!(previewing.cancel_preview && previewing.sync_now.is_err());
        let review_preview = job_gates(GateInput {
            previewing: true,
            blocked: true,
            ..base
        });
        assert_eq!(
            review_preview.sync_now,
            Err("Review the changes when the preview finishes.")
        );
        assert!(job_gates(GateInput::default()).sync_now.is_err());
    }

    #[test]
    fn row_action_never_retries_a_pending_review() {
        let mut v = view(JobStatus::Offline);
        assert_eq!(row_action(Some(&v), false, false), RowAction::Retry);
        v.block = Some(Block {
            reason: BlockReason::NeedsBaseline,
            message: String::new(),
            since: Local::now(),
        });
        assert_eq!(row_action(Some(&v), false, false), RowAction::Review);
        v.status = JobStatus::Paused;
        assert_eq!(row_action(Some(&v), false, false), RowAction::Review);
        assert_eq!(row_action(Some(&v), true, false), RowAction::OpenPreview);
        let auth = view(JobStatus::AuthExpired);
        assert_eq!(row_action(Some(&auth), false, false), RowAction::Reconnect);
        let idle = view(JobStatus::Idle);
        assert_eq!(row_action(Some(&idle), false, false), RowAction::None);
        assert_eq!(row_action(Some(&idle), false, true), RowAction::Review);
        let mut running = view(JobStatus::Syncing);
        running.running = true;
        running.block = v.block.clone();
        assert_eq!(row_action(Some(&running), false, false), RowAction::None);
    }
}
