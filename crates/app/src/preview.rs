//! App-owned background previews (dry runs). A preview belongs to its job, not to a
//! window: closing the review window only hides it, and the run keeps going here.
//! Each preview carries the job's input revision and a generation number, so a late
//! result from an older preview, or one computed for paths or rules that have since
//! changed, can never be confirmed.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use gdrive_sync_core::config::{AppConfig, Job, LogLevel};
use gdrive_sync_core::hooks::{self, ExitInfo};
use gdrive_sync_core::preview::{input_revision, lock_retry_delay, PlanSummary, PreviewPhase};
use gdrive_sync_core::rclone::{
    locked_bisync_argv, newer_from_remote_argv, spawn_streaming, ArgOptions, ProcessHandle, RunKind,
};
use gdrive_sync_core::remote;
use gdrive_sync_core::runlog::{
    analyze_run, dry_run_copies, merge_resync_plan, planned_changes, Issue, PlannedChange,
};
use gdrive_sync_core::state::BlockReason;
use gdrive_sync_core::{AppPaths, LOCKED_EXIT_CODE};
use relm4::gtk;

use crate::app::AppMsg;

/// Why a preview run ended without a plan.
#[derive(Debug, Clone)]
pub enum RunFailure {
    /// Another run holds the job's lock; retried with backoff.
    Locked,
    /// Google Drive could not be reached.
    Offline,
    /// Anything else, as one plain sentence.
    Failed(String),
    /// A plain preview hit a problem that a reviewed run resolves (too many
    /// deletes, lost listings): the sentence, and the block reason whose review
    /// to offer.
    NeedsReview(String, BlockReason),
}

#[derive(Debug)]
pub enum PreviewEventKind {
    Phase(PreviewPhase),
    Done(Result<(Vec<PlannedChange>, PlanSummary), RunFailure>),
}

/// Sent from a running preview to the app (through AppMsg, so it is Send).
#[derive(Debug)]
pub struct PreviewEvent {
    pub job_id: String,
    pub generation: u64,
    pub kind: PreviewEventKind,
}

#[derive(Debug, Clone)]
pub struct PreviewResult {
    pub changes: Vec<PlannedChange>,
    pub summary: PlanSummary,
}

#[derive(Debug, Clone)]
pub enum TaskState {
    Running(PreviewPhase),
    WaitingForLock {
        attempt: usize,
        retry_at: Instant,
    },
    Ready(Rc<PreviewResult>),
    Failed {
        message: String,
        offline: bool,
        /// The reviewed run to offer instead (see BlockReason::preview_follow_up).
        follow_up: Option<BlockReason>,
    },
}

pub struct PreviewTask {
    pub job_id: String,
    pub kind: RunKind,
    pub revision: u64,
    pub generation: u64,
    pub state: TaskState,
    /// Lock retries used so far, carried across the restarted runs of one preview.
    lock_attempt: usize,
    cancelled: Rc<Cell<bool>>,
    handle: Rc<RefCell<Option<ProcessHandle>>>,
}

impl PreviewTask {
    pub fn is_active(&self) -> bool {
        matches!(
            self.state,
            TaskState::Running(_) | TaskState::WaitingForLock { .. }
        )
    }

    /// Plain progress text for the task strip and the review window.
    pub fn progress_text(&self) -> String {
        match &self.state {
            TaskState::Running(p) => p.describe(self.kind),
            TaskState::WaitingForLock { retry_at, .. } => {
                let secs = retry_at.saturating_duration_since(Instant::now()).as_secs();
                format!(
                    "Waiting for another sync of this folder to finish (trying again in {secs} s)"
                )
            }
            TaskState::Ready(_) => "Preview ready".into(),
            TaskState::Failed { .. } => "Preview stopped".into(),
        }
    }

    /// Whether this result may be confirmed for a job currently at `revision`.
    pub fn confirmable(&self, revision: Option<u64>) -> bool {
        matches!(self.state, TaskState::Ready(_)) && revision == Some(self.revision)
    }

    fn stop(&self) {
        self.cancelled.set(true);
        if let Some(h) = self.handle.borrow().as_ref() {
            h.cancel();
        }
    }
}

/// What the app should tell the user after an event.
pub enum Notice {
    Ready(String),
    Failed(String, String),
    /// Locked: retry `job_id` with this generation after the delay.
    RetryAfter(String, u64, std::time::Duration),
}

#[derive(Default)]
pub struct PreviewManager {
    tasks: HashMap<String, PreviewTask>,
    next_generation: u64,
}

impl PreviewManager {
    pub fn get(&self, job_id: &str) -> Option<&PreviewTask> {
        self.tasks.get(job_id)
    }

    pub fn is_previewing(&self, job_id: &str) -> bool {
        self.tasks.get(job_id).is_some_and(PreviewTask::is_active)
    }

    /// Running or waiting previews, in a stable order.
    pub fn active(&self) -> Vec<&PreviewTask> {
        let mut v: Vec<&PreviewTask> = self.tasks.values().filter(|t| t.is_active()).collect();
        v.sort_by_key(|t| t.generation);
        v
    }

    /// Start (or restart) the preview of a job. Any earlier preview of the job is
    /// cancelled and its late results are ignored. With `wait_first` (a sync of the
    /// job is running) the preview queues behind it with the lock backoff.
    pub fn start(
        &mut self,
        cfg: &AppConfig,
        paths: &AppPaths,
        job: &Job,
        kind: RunKind,
        wait_first: bool,
        tx: &relm4::Sender<AppMsg>,
    ) -> Option<Notice> {
        self.cancel(&job.id);
        self.next_generation += 1;
        let generation = self.next_generation;
        let task = PreviewTask {
            job_id: job.id.clone(),
            kind,
            revision: input_revision(job),
            generation,
            state: TaskState::Running(PreviewPhase::Queued),
            lock_attempt: 0,
            cancelled: Rc::new(Cell::new(false)),
            handle: Rc::new(RefCell::new(None)),
        };
        self.tasks.insert(job.id.clone(), task);
        if wait_first {
            return self.locked(&job.id, generation, 0);
        }
        self.spawn(cfg, paths, job, tx);
        None
    }

    /// A lock retry timer fired. `still_running`: a sync of the job is still active.
    pub fn retry(
        &mut self,
        cfg: &AppConfig,
        paths: &AppPaths,
        job: &Job,
        generation: u64,
        still_running: bool,
        tx: &relm4::Sender<AppMsg>,
    ) -> Option<Notice> {
        let attempt = match self.tasks.get(&job.id) {
            Some(t) if t.generation == generation => match t.state {
                TaskState::WaitingForLock { attempt, .. } => attempt,
                _ => return None,
            },
            _ => return None,
        };
        if still_running {
            return self.locked(&job.id, generation, attempt + 1);
        }
        if let Some(t) = self.tasks.get_mut(&job.id) {
            t.state = TaskState::Running(PreviewPhase::Queued);
            // If this run hits the lock again, the next wait is the longer one.
            t.lock_attempt = attempt + 1;
        }
        self.spawn(cfg, paths, job, tx);
        None
    }

    fn locked(&mut self, job_id: &str, generation: u64, attempt: usize) -> Option<Notice> {
        let task = self.tasks.get_mut(job_id)?;
        match lock_retry_delay(attempt) {
            Some(delay) => {
                task.state = TaskState::WaitingForLock {
                    attempt,
                    retry_at: Instant::now() + delay,
                };
                Some(Notice::RetryAfter(job_id.to_string(), generation, delay))
            }
            None => {
                let message = "Another sync of this folder kept running, so the preview did not start. Try again when it finishes.".to_string();
                task.state = TaskState::Failed {
                    message: message.clone(),
                    offline: false,
                    follow_up: None,
                };
                Some(Notice::Failed(job_id.to_string(), message))
            }
        }
    }

    /// Apply an event from a running preview. Events from an older generation, or
    /// for a preview that was cancelled, are dropped.
    pub fn on_event(&mut self, ev: PreviewEvent) -> Option<Notice> {
        let task = self.tasks.get_mut(&ev.job_id)?;
        if task.generation != ev.generation || task.cancelled.get() {
            return None;
        }
        match ev.kind {
            PreviewEventKind::Phase(p) => {
                task.state = TaskState::Running(p);
                None
            }
            PreviewEventKind::Done(Ok((changes, summary))) => {
                task.state = TaskState::Ready(Rc::new(PreviewResult { changes, summary }));
                Some(Notice::Ready(ev.job_id))
            }
            PreviewEventKind::Done(Err(RunFailure::Locked)) => {
                let attempt = task.lock_attempt;
                self.locked(&ev.job_id, ev.generation, attempt)
            }
            PreviewEventKind::Done(Err(f)) => {
                let (message, offline, follow_up) = match f {
                    RunFailure::Offline => ("Couldn't reach Google Drive.".to_string(), true, None),
                    RunFailure::Failed(m) => (m, false, None),
                    RunFailure::NeedsReview(m, reason) => (m, false, Some(reason)),
                    RunFailure::Locked => unreachable!(),
                };
                task.state = TaskState::Failed {
                    message: message.clone(),
                    offline,
                    follow_up,
                };
                Some(Notice::Failed(ev.job_id, message))
            }
        }
    }

    /// Explicit "Cancel preview": stops only this job's preview.
    pub fn cancel(&mut self, job_id: &str) -> bool {
        match self.tasks.remove(job_id) {
            Some(t) => {
                t.stop();
                true
            }
            None => false,
        }
    }

    pub fn cancel_all(&mut self) {
        let ids: Vec<String> = self.tasks.keys().cloned().collect();
        for id in ids {
            self.cancel(&id);
        }
    }

    /// Drop a finished preview (confirmed or no longer needed). Running ones stay.
    pub fn forget_finished(&mut self, job_id: &str) {
        if self.tasks.get(job_id).is_some_and(|t| !t.is_active()) {
            self.tasks.remove(job_id);
        }
    }

    fn spawn(&self, cfg: &AppConfig, paths: &AppPaths, job: &Job, tx: &relm4::Sender<AppMsg>) {
        let Some(task) = self.tasks.get(&job.id) else {
            return;
        };
        let ctx = RunCtx {
            cfg: cfg.clone(),
            paths: paths.clone(),
            job: job.clone(),
            kind: task.kind,
            generation: task.generation,
            tx: tx.clone(),
            cancelled: task.cancelled.clone(),
            handle: task.handle.clone(),
        };
        gtk::glib::spawn_future_local(async move {
            let result = ctx.run().await;
            if !ctx.cancelled.get() {
                ctx.send(PreviewEventKind::Done(result));
            }
        });
    }
}

struct RunCtx {
    cfg: AppConfig,
    paths: AppPaths,
    job: Job,
    kind: RunKind,
    generation: u64,
    tx: relm4::Sender<AppMsg>,
    cancelled: Rc<Cell<bool>>,
    handle: Rc<RefCell<Option<ProcessHandle>>>,
}

impl RunCtx {
    fn send(&self, kind: PreviewEventKind) {
        self.tx.emit(AppMsg::Preview(PreviewEvent {
            job_id: self.job.id.clone(),
            generation: self.generation,
            kind,
        }));
    }

    async fn run(&self) -> Result<(Vec<PlannedChange>, PlanSummary), RunFailure> {
        let mut all_lines: Vec<String> = Vec::new();
        let mut newer_on_drive: Vec<String> = Vec::new();
        let gone = || RunFailure::Failed("The preview was cancelled.".into());

        if self.kind == RunKind::ResyncDryRun {
            self.send(PreviewEventKind::Phase(PreviewPhase::CheckFiles));
            let (c, j) = (self.cfg.clone(), self.job.clone());
            match gtk::gio::spawn_blocking(move || remote::ensure_check_files(&c, &j)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let text = format!("{e:#}");
                    eprintln!("preview {}: check files: {text}", self.job.id);
                    return Err(classify_text(&text));
                }
                Err(_) => {
                    return Err(RunFailure::Failed(
                        "Preparing both sides failed unexpectedly.".into(),
                    ))
                }
            }
            if self.cancelled.get() {
                return Err(gone());
            }
            self.send(PreviewEventKind::Phase(PreviewPhase::NewerOnDrive));
            let argv = newer_from_remote_argv(
                &self.cfg,
                &self.job,
                &self.paths,
                true,
                None,
                std::path::Path::new("/"),
            );
            let (lines, code) = self.run_rclone(argv).await?;
            if self.cancelled.get() {
                return Err(gone());
            }
            if code != Some(0) {
                self.record(&lines, code);
                return Err(classify(self.kind, &lines, code));
            }
            newer_on_drive = dry_run_copies(&lines.join(
                "
",
            ));
            all_lines.extend(lines);
        }

        self.send(PreviewEventKind::Phase(PreviewPhase::Compare));
        // A change of backend flags renames the listings bisync looks for; carry the
        // prior ones over so the preview does not fail as if they were lost.
        let (p, c, id, kind) = (
            self.paths.clone(),
            self.cfg.clone(),
            self.job.id.clone(),
            self.kind,
        );
        gtk::gio::spawn_blocking(move || hooks::adopt_listings(&p, &c, &id, kind))
            .await
            .ok();
        let mut argv = locked_bisync_argv(
            &self.cfg,
            &self.job,
            &self.paths,
            self.kind,
            &ArgOptions::default(),
        )
        .map_err(|e| RunFailure::Failed(format!("The preview could not be prepared: {e:#}")))?;
        // The planned changes are logged at INFO; make sure they are visible.
        if matches!(self.job.log_level, LogLevel::Notice | LogLevel::Error) {
            argv.push("--log-level=INFO".into());
        }
        let (lines, code) = self.run_rclone(argv).await?;
        if code == Some(LOCKED_EXIT_CODE) {
            return Err(RunFailure::Locked);
        }
        all_lines.extend(lines.iter().cloned());
        // The full output goes to the job log (View Log), never to the screen.
        self.record(&all_lines, code);
        if self.cancelled.get() {
            return Err(gone());
        }
        if code != Some(0) {
            return Err(classify(self.kind, &lines, code));
        }
        let mut changes = planned_changes(&lines.join(
            "
",
        ));
        if self.kind == RunKind::ResyncDryRun {
            changes = merge_resync_plan(&newer_on_drive, changes);
        }
        let local = self.job.local_path.clone();
        let summary = gtk::gio::spawn_blocking(move || {
            let s = PlanSummary::from_plan(&changes, &newer_on_drive, &local);
            (changes, s)
        })
        .await
        .map_err(|_| RunFailure::Failed("Summarizing the preview failed unexpectedly.".into()))?;
        Ok(summary)
    }

    fn record(&self, lines: &[String], code: Option<i32>) {
        let exit = code
            .map(ExitInfo::Exited)
            .unwrap_or(ExitInfo::Signaled("TERM".into()));
        let (p, id, kind, recorded) = (
            self.paths.clone(),
            self.job.id.clone(),
            self.kind,
            lines.to_vec(),
        );
        crate::ui::run_blocking(
            move || hooks::record_app_run(&p, &id, kind, &recorded, exit),
            |r| {
                if let Err(e) = r {
                    eprintln!("recording preview: {e:#}");
                }
            },
        );
    }

    /// Run one rclone command and collect its output without showing it.
    async fn run_rclone(
        &self,
        argv: Vec<String>,
    ) -> Result<(Vec<String>, Option<i32>), RunFailure> {
        enum Ev {
            Line(String),
            Exit(Option<i32>),
        }
        let (etx, erx) = async_channel::unbounded::<Ev>();
        let etx2 = etx.clone();
        let mut cmd = std::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        let h = spawn_streaming(
            cmd,
            move |l| {
                let _ = etx.send_blocking(Ev::Line(l));
            },
            move |c| {
                let _ = etx2.send_blocking(Ev::Exit(c));
            },
        )
        .map_err(|e| RunFailure::Failed(format!("rclone could not be started: {e:#}")))?;
        *self.handle.borrow_mut() = Some(h);
        let mut lines = Vec::new();
        let mut code = None;
        while let Ok(ev) = erx.recv().await {
            match ev {
                Ev::Line(l) => lines.push(l),
                Ev::Exit(c) => {
                    code = c;
                    break;
                }
            }
        }
        self.handle.borrow_mut().take();
        Ok((lines, code))
    }
}

fn classify(kind: RunKind, lines: &[String], code: Option<i32>) -> RunFailure {
    if code == Some(LOCKED_EXIT_CODE) {
        return RunFailure::Locked;
    }
    let analysis = analyze_run(&lines.iter().map(String::as_str).collect::<Vec<_>>(), code);
    // A plain preview does not block the job (only scheduled runs do), so offer the
    // reviewed run that resolves the problem instead of waiting for a scheduled
    // run to block the job first.
    if let Some((reason, _)) = analysis
        .issue
        .as_ref()
        .and_then(|i| BlockReason::preview_follow_up(kind, i))
    {
        let i = analysis.issue.as_ref().expect("checked above");
        return RunFailure::NeedsReview(
            format!(
                "The preview couldn't finish ({}), so the real run is not offered. {}",
                i.title().to_lowercase(),
                reason.advice()
            ),
            reason,
        );
    }
    match analysis.issue {
        Some(Issue::Offline(_)) => RunFailure::Offline,
        Some(Issue::AuthExpired(_)) => RunFailure::Failed(
            "Google authorization expired. Reconnect the account, then try again.".into(),
        ),
        Some(i) => RunFailure::Failed(format!(
            "The preview couldn't finish ({}), so the real run is not offered.",
            i.title().to_lowercase()
        )),
        None => RunFailure::Failed(
            "The preview couldn't finish, so the real run is not offered.".into(),
        ),
    }
}

fn classify_text(text: &str) -> RunFailure {
    // Setup steps (check files, the copy step) never offer a follow-up review.
    classify(RunKind::ResyncDryRun, &[text.to_string()], Some(1))
}
