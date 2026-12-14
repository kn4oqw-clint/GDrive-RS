//! Main window: job list, job dashboard, and the coordination logic (polling,
//! watchdog alerts, file watchers, follow-up runs, tray).

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use chrono::Local;
use gdrive_sync_core::config::{AppConfig, GlobalSettings, Job};
use gdrive_sync_core::filters::{FilterMatcher, FilterMode, FilterRule};
use gdrive_sync_core::rc::{human_bytes, human_duration};
use gdrive_sync_core::rclone::{rclone_version, RunKind, MIN_BISYNC_VERSION};
use gdrive_sync_core::state::{BlockReason, FileLock, Outcome, StateStore};
use gdrive_sync_core::status::{overall, Alert, JobStatus, JobView, Watchdog};
use gdrive_sync_core::units::UnitManager;
use gdrive_sync_core::watcher::{FollowUpQueue, JobWatcher, WatchProblem};
use gdrive_sync_core::{remote, sysinfo, AppPaths, APP_ID};
use relm4::{adw, gtk, Component, ComponentParts, ComponentSender, RelmApp};

use crate::poll::{self, PollResult};
use crate::tray::{self, TrayHandle};
use crate::ui::{self, format_time};
use crate::{dialogs, notify};

pub fn run(hidden: bool) {
    let app = RelmApp::new(APP_ID)
        .with_args(Vec::new())
        .visible_on_activate(false);
    relm4::set_global_css(ui::CSS);
    app.run::<App>(hidden);
}

#[derive(Debug)]
pub enum AppMsg {
    Tick,
    Select(String),
    NewJob,
    EditJob,
    /// A job from the editor (job, is_new). The editor window, now showing a loading
    /// page, is handed over in `WindowHandoff` to continue into the review.
    JobSaved(Box<Job>, bool),
    DeleteJob,
    DeleteConfirmed(String),
    EditFilters,
    /// Rules from the exclusions window, handed over in `WindowHandoff` to continue
    /// into the review if one is needed.
    FiltersSaved(String, FilterMode, Vec<FilterRule>),
    SyncNow,
    DryRun,
    TogglePause,
    StopRun,
    RestartNow,
    OpenLocal,
    OpenRemote,
    ViewLog,
    AlertAction,
    StartReview(String, RunKind),
    ReviewConfirmed(String, RunKind),
    OpenSettings,
    SettingsSaved(Box<GlobalSettings>, bool),
    ManageRemotes,
    Reauthorize(Option<String>),
    RemoteAuthorized(String),
    OpenAbout,
    WatchFired(String),
    WatchProblem(String, String),
    ShowWindow,
    PauseAll,
    ResumeAll,
    Quit,
}

/// Windows a dialog hands to the app by job id before sending its message, so the
/// app can keep using the same window. Messages must be Send (the tray and file
/// watchers send them from other threads) and GTK windows are not, so windows travel
/// through this UI-thread-only map instead.
pub type WindowHandoff = Rc<std::cell::RefCell<HashMap<String, adw::Window>>>;

#[derive(Debug)]
pub enum CmdMsg {
    Polled(Box<PollResult>),
    Startup {
        version: Result<String, String>,
        reconcile: Result<(), String>,
    },
    OpenUrl(Result<String, String>),
    /// Units written, daemon reloaded and timer applied for a saved job.
    JobSetupDone {
        job_id: String,
        is_new: bool,
        result: Result<(), String>,
    },
    Toast(String),
    Error(String, String),
}

pub struct App {
    paths: AppPaths,
    exe: PathBuf,
    cfg: AppConfig,
    views: HashMap<String, JobView>,
    selected: Option<String>,
    watchdog: Watchdog,
    followups: FollowUpQueue,
    watchers: HashMap<String, JobWatcher>,
    watch_problems: HashMap<String, String>,
    tray: Option<TrayHandle>,
    tray_error: Option<String>,
    poll_in_flight: bool,
    last_poll: Option<Instant>,
    force_poll: bool,
    systemd_error: Option<String>,
    startup_problem: Option<String>,
    rclone_version: Option<String>,
    list_dirty: bool,
    hide_on_close: Rc<Cell<bool>>,
    /// Editor windows showing a loading page while their job's setup runs.
    setup_windows: HashMap<String, adw::Window>,
    handoff: WindowHandoff,
    /// The open review window of each job; at most one per job.
    review_windows: HashMap<String, adw::Window>,
    _ui_lock: Option<FileLock>,
}

pub struct AppWidgets {
    toasts: adw::ToastOverlay,
    job_list: gtk::ListBox,
    job_rows: HashMap<String, (gtk::ListBoxRow, gtk::Image, gtk::Label)>,
    stack: gtk::Stack,
    sys_banner: gtk::Box,
    sys_banner_text: gtk::Label,
    d: Dashboard,
}

struct Dashboard {
    title: gtk::Label,
    subtitle: gtk::Label,
    status_icon: gtk::Image,
    headline: gtk::Label,
    detail: gtk::Label,
    alert: gtk::Box,
    alert_title: gtk::Label,
    alert_text: gtk::Label,
    alert_button: gtk::Button,
    f_last: gtk::Label,
    f_next: gtk::Label,
    f_speed: gtk::Label,
    f_progress: gtk::Label,
    f_errors: gtk::Label,
    f_watch: gtk::Label,
    sync_btn: gtk::Button,
    dry_btn: gtk::Button,
    pause_btn: gtk::Button,
    stop_btn: gtk::Button,
    restart_btn: gtk::Button,
    transfers: gtk::ListBox,
    log_tail: gtk::Label,
    recent_box: gtk::Box,
    recent: gtk::ListBox,
    history: gtk::ListBox,
}

impl App {
    fn units(&self) -> UnitManager<'_> {
        UnitManager {
            paths: &self.paths,
            exe: &self.exe,
        }
    }

    fn store(&self) -> StateStore {
        StateStore::new(&self.paths)
    }

    fn selected_job(&self) -> Option<&Job> {
        self.selected.as_deref().and_then(|id| self.cfg.job(id))
    }

    fn save_config(&self) -> Result<(), String> {
        self.cfg.save(&self.paths).map_err(|e| format!("{e:#}"))
    }

    fn running(&self, id: &str) -> bool {
        self.views.get(id).is_some_and(|v| v.running)
    }

    /// Whether automatic or "Sync now" runs are allowed right now.
    fn may_sync(&self, id: &str) -> Result<(), String> {
        let store = self.store();
        if let Some(b) = store.blocked(id) {
            return Err(format!("{}. Review the job first.", b.reason.title()));
        }
        if store.is_paused(id) {
            return Err("The job is paused.".into());
        }
        Ok(())
    }

    fn start_sync(&mut self, id: &str) -> Result<(), String> {
        self.may_sync(id)?;
        self.units().start_sync(id).map_err(|e| format!("{e:#}"))?;
        self.force_poll = true;
        Ok(())
    }

    fn sync_watchers(&mut self, sender: &ComponentSender<Self>) {
        let wanted: Vec<Job> = self
            .cfg
            .jobs
            .iter()
            .filter(|j| j.watch_enabled && j.local_path.is_dir())
            .cloned()
            .collect();
        self.watchers
            .retain(|id, _| wanted.iter().any(|j| &j.id == id));
        for job in wanted {
            if self.watchers.contains_key(&job.id) {
                continue;
            }
            let matcher = FilterMatcher::new(job.filter_mode, &job.rules, &job.check_filename);
            let tx = sender.input_sender().clone();
            let tx2 = tx.clone();
            let (id, id2) = (job.id.clone(), job.id.clone());
            match JobWatcher::start(
                job.local_path.clone(),
                matcher,
                Duration::from_secs(job.debounce_secs.max(1) as u64),
                move || tx.emit(AppMsg::WatchFired(id.clone())),
                move |p| {
                    let text = match p {
                        WatchProblem::WatchLimit(m) | WatchProblem::Other(m) => m,
                    };
                    tx2.emit(AppMsg::WatchProblem(id2.clone(), text));
                },
            ) {
                Ok(w) => {
                    self.watch_problems.remove(&job.id);
                    self.watchers.insert(job.id.clone(), w);
                }
                Err(e) => {
                    self.watch_problems.insert(job.id.clone(), format!("{e:#}"));
                }
            }
        }
    }

    fn restart_watcher(&mut self, id: &str, sender: &ComponentSender<Self>) {
        self.watchers.remove(id);
        self.sync_watchers(sender);
    }

    fn start_poll(&mut self, sender: &ComponentSender<Self>) {
        self.poll_in_flight = true;
        self.force_poll = false;
        self.last_poll = Some(Instant::now());
        let cfg = self.cfg.clone();
        let paths = self.paths.clone();
        sender.spawn_oneshot_command(move || CmdMsg::Polled(Box::new(poll::poll(&cfg, &paths))));
    }

    fn label_of(&self, id: &str) -> String {
        self.cfg
            .job(id)
            .map(|j| j.display_label().to_string())
            .unwrap_or_else(|| id.to_string())
    }

    fn handle_alert(&self, alert: Alert, widgets: &AppWidgets) {
        let s = &self.cfg.settings;
        let (summary, body, urgent, enabled) = match alert {
            Alert::ProlongedFailure { job_id, message } => (format!("Sync failing: {}", self.label_of(&job_id)), message, true, s.notify_failures),
            Alert::Blocked { job_id, message } => (
                format!("Sync stopped: {}", self.label_of(&job_id)),
                format!("{message}\nOpen the app to review."),
                true,
                s.notify_failures,
            ),
            Alert::AuthExpired { job_id, message } => (
                format!("Google authorization expired: {}", self.label_of(&job_id)),
                format!("Re-authorize the remote in the app. ({message})"),
                true,
                s.notify_auth_problems,
            ),
            Alert::Stalled { job_id, minutes } => (
                format!("Sync stalled: {}", self.label_of(&job_id)),
                format!("No progress for {minutes} minutes. Use \"Restart\" in the app if it does not recover."),
                false,
                s.notify_failures,
            ),
            Alert::LargeSync { job_id, files } => {
                (format!("Large sync finished: {}", self.label_of(&job_id)), format!("{files} files changed."), false, true)
            }
            Alert::Recovered { job_id } => {
                (format!("Sync recovered: {}", self.label_of(&job_id)), "The last run succeeded.".into(), false, s.notify_failures)
            }
        };
        widgets.toasts.add_toast(adw::Toast::new(&summary));
        if enabled {
            notify::send(&summary, &body, urgent);
        }
    }

    fn update_tray(&self) {
        let statuses: Vec<JobStatus> = self
            .cfg
            .jobs
            .iter()
            .filter_map(|j| self.views.get(&j.id).map(|v| v.status))
            .collect();
        let status = overall(&statuses);
        let summary = self
            .cfg
            .jobs
            .iter()
            .map(|j| {
                let st = self
                    .views
                    .get(&j.id)
                    .map(|v| v.status.label())
                    .unwrap_or("Checking");
                format!("{}: {st}", j.display_label())
            })
            .collect::<Vec<_>>()
            .join("\n");
        let all_paused =
            !self.cfg.jobs.is_empty() && statuses.iter().all(|s| *s == JobStatus::Paused);
        if let Some(t) = &self.tray {
            t.update(|m| {
                m.status = status;
                m.summary = if summary.is_empty() {
                    "No sync jobs".into()
                } else {
                    summary
                };
                m.all_paused = all_paused;
            });
        }
    }

    fn set_paused(&mut self, id: &str, paused: bool) -> Result<(), String> {
        let job = self.cfg.job(id).cloned().ok_or("no such job")?;
        self.store()
            .set_paused(id, paused)
            .map_err(|e| format!("{e:#}"))?;
        self.units()
            .apply_timer_state(&job, paused)
            .map_err(|e| format!("{e:#}"))?;
        if paused {
            self.followups.forget(id);
        }
        self.force_poll = true;
        Ok(())
    }

    fn on_job_saved(
        &mut self,
        job: Job,
        is_new: bool,
        sender: &ComponentSender<Self>,
    ) -> Result<(), String> {
        let store = self.store();
        let id = job.id.clone();
        let previous = self.cfg.job(&id).cloned();
        let mut needs_review = is_new;
        if is_new {
            let mut job = job;
            job.rc_slot = self.cfg.next_rc_slot();
            job.created = Some(Local::now());
            self.cfg.jobs.push(job);
            // No automatic run may happen before the reviewed initial resync.
            store
                .block(
                    &id,
                    BlockReason::NeedsBaseline,
                    "New job: review the initial sync before it starts.",
                )
                .map_err(|e| format!("{e:#}"))?;
        } else if let (Some(prev), Some(slot)) = (previous, self.cfg.job_mut(&id)) {
            let paths_changed = prev.local_path != job.local_path
                || prev.remote != job.remote
                || prev.remote_path != job.remote_path;
            let filters_changed = prev.check_filename != job.check_filename;
            *slot = Job {
                rules: prev.rules.clone(),
                filter_mode: prev.filter_mode,
                rc_slot: prev.rc_slot,
                created: prev.created,
                ..job
            };
            if paths_changed {
                needs_review = true;
                store
                    .block(
                        &id,
                        BlockReason::NeedsBaseline,
                        "The local or remote folder changed: a new baseline is required.",
                    )
                    .map_err(|e| format!("{e:#}"))?;
                store
                    .update(&id, |s| s.baseline_established = false)
                    .map_err(|e| format!("{e:#}"))?;
            } else if filters_changed && store.load(&id).baseline_established {
                store
                    .block(
                        &id,
                        BlockReason::FiltersChanged,
                        "The check file name changed.",
                    )
                    .map_err(|e| format!("{e:#}"))?;
            }
        }
        self.save_config()?;
        self.restart_watcher(&id, sender);
        self.selected = Some(id.clone());
        self.list_dirty = true;
        self.force_poll = true;

        // systemctl calls can take seconds; run them off the UI thread while the
        // editor window shows its loading page. JobSetupDone continues from there.
        let (cfg, paths, exe) = (self.cfg.clone(), self.paths.clone(), self.exe.clone());
        let paused = store.is_paused(&id);
        sender.spawn_oneshot_command(move || {
            let job = cfg.job(&id).cloned().expect("just saved");
            let units = UnitManager {
                paths: &paths,
                exe: &exe,
            };
            let result = units
                .write_job_files(&cfg, &job)
                .and_then(|_| gdrive_sync_core::units::systemctl(&["daemon-reload"]).map(|_| ()))
                .and_then(|_| units.apply_timer_state(&job, paused))
                .map_err(|e| format!("{e:#}"));
            CmdMsg::JobSetupDone {
                job_id: id,
                is_new: needs_review,
                result,
            }
        });
        Ok(())
    }

    /// Show the review for a job: in `reuse` if given, else in the job's existing
    /// review window (brought to the front), else in a new window. One per job.
    fn show_review(
        &mut self,
        id: &str,
        kind: RunKind,
        reuse: Option<adw::Window>,
        parent: &gtk::Window,
        sender: &ComponentSender<Self>,
    ) {
        let Some(job) = self.cfg.job(id).cloned() else {
            return;
        };
        let tx = sender.input_sender().clone();
        let existing = self
            .review_windows
            .get(id)
            .filter(|w| w.is_visible())
            .cloned();
        let win = match (reuse, existing) {
            (Some(w), old) => {
                if let Some(old) = old.filter(|o| o != &w) {
                    old.close();
                }
                dialogs::review::show_in(&w, &self.cfg, &self.paths, job, kind, tx);
                w.present();
                w
            }
            (None, Some(w)) => {
                w.present();
                return;
            }
            (None, None) => dialogs::review::open(parent, &self.cfg, &self.paths, job, kind, tx),
        };
        self.review_windows.insert(id.to_string(), win);
    }

    fn on_filters_saved(
        &mut self,
        id: &str,
        mode: FilterMode,
        rules: Vec<FilterRule>,
        sender: &ComponentSender<Self>,
    ) -> Result<bool, String> {
        let Some(job) = self.cfg.job_mut(id) else {
            return Ok(false);
        };
        if job.filter_mode == mode && job.rules == rules {
            return Ok(false);
        }
        job.filter_mode = mode;
        job.rules = rules;
        let job = job.clone();
        self.save_config()?;
        self.units()
            .write_job_files(&self.cfg, &job)
            .map_err(|e| format!("{e:#}"))?;
        let store = self.store();
        if store.load(id).baseline_established {
            store
                .block(id, BlockReason::FiltersChanged, "Filter rules changed. rclone bisync needs a reviewed re-baseline before syncing again.")
                .map_err(|e| format!("{e:#}"))?;
        }
        self.restart_watcher(id, sender);
        self.force_poll = true;
        Ok(true)
    }

    fn delete_job(&mut self, id: &str) -> Result<(), String> {
        self.units().remove_job(id).map_err(|e| format!("{e:#}"))?;
        self.store().purge(id).map_err(|e| format!("{e:#}"))?;
        self.cfg.jobs.retain(|j| j.id != id);
        self.save_config()?;
        self.watchers.remove(id);
        self.views.remove(id);
        self.watchdog.forget(id);
        self.followups.forget(id);
        self.selected = self.cfg.jobs.first().map(|j| j.id.clone());
        self.list_dirty = true;
        Ok(())
    }

    fn update_inner(
        &mut self,
        msg: AppMsg,
        sender: &ComponentSender<Self>,
        widgets: &mut AppWidgets,
        root: &adw::ApplicationWindow,
    ) {
        let toast = |t: &str| widgets.toasts.add_toast(adw::Toast::new(t));
        let window: &gtk::Window = root.upcast_ref();
        match msg {
            AppMsg::Tick => {
                let any_running = self.views.values().any(|v| v.running);
                let interval = Duration::from_millis(if any_running {
                    self.cfg.settings.poll_active_ms
                } else {
                    self.cfg.settings.poll_idle_ms
                });
                let due = self.force_poll || self.last_poll.is_none_or(|t| t.elapsed() >= interval);
                if due && !self.poll_in_flight {
                    self.start_poll(sender);
                }
            }
            AppMsg::Select(id) => {
                if self.selected.as_deref() != Some(&id) {
                    self.selected = Some(id);
                }
            }
            AppMsg::NewJob => dialogs::job_editor::open(
                window,
                &self.cfg,
                None,
                sender.input_sender().clone(),
                self.handoff.clone(),
            ),
            AppMsg::EditJob => {
                if let Some(job) = self.selected_job().cloned() {
                    dialogs::job_editor::open(
                        window,
                        &self.cfg,
                        Some(job),
                        sender.input_sender().clone(),
                        self.handoff.clone(),
                    );
                }
            }
            AppMsg::JobSaved(job, is_new) => {
                let id = job.id.clone();
                let editor = self.handoff.borrow_mut().remove(&id);
                match self.on_job_saved(*job, is_new, sender) {
                    // The editor keeps its loading page until JobSetupDone.
                    Ok(()) => {
                        if let Some(w) = editor {
                            self.setup_windows.insert(id, w);
                        }
                    }
                    Err(e) => {
                        if let Some(w) = editor {
                            w.close();
                        }
                        ui::error_dialog(window, "Could not save the job", &e);
                    }
                }
            }
            AppMsg::DeleteJob => {
                if let Some(job) = self.selected_job() {
                    let tx = sender.input_sender().clone();
                    let id = job.id.clone();
                    ui::confirm(
                        window,
                        &format!("Delete job \"{}\"?", job.display_label()),
                        "Its timer, service and filter rules are removed. No files are deleted, locally or on Google Drive.",
                        "Delete Job",
                        true,
                        move || tx.emit(AppMsg::DeleteConfirmed(id.clone())),
                    );
                }
            }
            AppMsg::DeleteConfirmed(id) => match self.delete_job(&id) {
                Ok(()) => toast("Job deleted"),
                Err(e) => ui::error_dialog(window, "Could not delete the job", &e),
            },
            AppMsg::EditFilters => {
                if let Some(job) = self.selected_job().cloned() {
                    dialogs::filters::open(
                        window,
                        &self.cfg,
                        job,
                        sender.input_sender().clone(),
                        self.handoff.clone(),
                    );
                }
            }
            AppMsg::FiltersSaved(id, mode, rules) => {
                let filters_win = self.handoff.borrow_mut().remove(&id);
                let close = |w: Option<adw::Window>| {
                    if let Some(w) = w {
                        w.close();
                    }
                };
                match self.on_filters_saved(&id, mode, rules, sender) {
                    Ok(true) if self.store().load(&id).baseline_established => {
                        // Continue in the same window with the required re-baseline review.
                        self.show_review(&id, RunKind::ResyncDryRun, filters_win, window, sender);
                    }
                    Ok(changed) => {
                        close(filters_win);
                        if changed {
                            toast("Exclusions saved");
                        }
                    }
                    Err(e) => {
                        close(filters_win);
                        ui::error_dialog(window, "Could not save exclusions", &e);
                    }
                }
            }
            AppMsg::SyncNow => {
                if let Some(id) = self.selected.clone() {
                    match self.start_sync(&id) {
                        Ok(()) => toast("Sync started"),
                        Err(e) => toast(&e),
                    }
                }
            }
            AppMsg::DryRun => {
                if let Some(id) = self.selected.clone() {
                    sender.input(AppMsg::StartReview(id, RunKind::DryRun));
                }
            }
            AppMsg::StartReview(id, kind) => {
                if self.running(&id) {
                    toast("A sync of this job is running. Try again when it finishes.");
                } else {
                    self.show_review(&id, kind, None, window, sender);
                }
            }
            AppMsg::ReviewConfirmed(id, kind) => {
                let Some(job) = self.cfg.job(&id).cloned() else {
                    return;
                };
                let result = match kind {
                    RunKind::Sync => self.start_sync(&id),
                    RunKind::Resync | RunKind::Force => self
                        .units()
                        .start_transient(&job, kind)
                        .map_err(|e| format!("{e:#}")),
                    _ => Err("Not a runnable kind".into()),
                };
                match result {
                    Ok(()) => {
                        self.force_poll = true;
                        toast(&format!(
                            "{} started. It keeps running if you close the window.",
                            kind.label()
                        ));
                    }
                    Err(e) => ui::error_dialog(window, "Could not start the run", &e),
                }
            }
            AppMsg::TogglePause => {
                if let Some(id) = self.selected.clone() {
                    let paused = self.store().is_paused(&id);
                    match self.set_paused(&id, !paused) {
                        Ok(()) => toast(if paused {
                            "Resumed"
                        } else {
                            "Paused. A running sync finishes first."
                        }),
                        Err(e) => ui::error_dialog(window, "Could not change pause state", &e),
                    }
                }
            }
            AppMsg::PauseAll | AppMsg::ResumeAll => {
                let pause = matches!(msg, AppMsg::PauseAll);
                let ids: Vec<String> = self.cfg.jobs.iter().map(|j| j.id.clone()).collect();
                let errors: Vec<String> = ids
                    .iter()
                    .filter_map(|id| self.set_paused(id, pause).err())
                    .collect();
                if errors.is_empty() {
                    toast(if pause {
                        "All jobs paused"
                    } else {
                        "All jobs resumed"
                    });
                } else {
                    ui::error_dialog(window, "Some jobs could not be changed", &errors.join("\n"));
                }
            }
            AppMsg::StopRun | AppMsg::RestartNow => {
                if let Some(id) = self.selected.clone() {
                    let restart = matches!(msg, AppMsg::RestartNow);
                    let may = self.may_sync(&id);
                    let paths = self.paths.clone();
                    let exe = self.exe.clone();
                    sender.spawn_oneshot_command(move || {
                        let units = UnitManager {
                            paths: &paths,
                            exe: &exe,
                        };
                        if let Err(e) = units.stop_runs(&id) {
                            return CmdMsg::Error(
                                "Could not stop the run".into(),
                                format!("{e:#}"),
                            );
                        }
                        if !restart {
                            return CmdMsg::Toast("Sync stopped".into());
                        }
                        match may.and_then(|_| units.start_sync(&id).map_err(|e| format!("{e:#}")))
                        {
                            Ok(()) => CmdMsg::Toast("Sync restarted".into()),
                            Err(e) => CmdMsg::Error("Stopped, but could not restart".into(), e),
                        }
                    });
                    self.force_poll = true;
                }
            }
            AppMsg::OpenLocal => {
                if let Some(job) = self.selected_job() {
                    if let Err(e) = ui::open_uri(&ui::file_uri(&job.local_path)) {
                        toast(&e);
                    }
                }
            }
            AppMsg::OpenRemote => {
                if let Some(job) = self.selected_job().cloned() {
                    let cfg = self.cfg.clone();
                    toast("Looking up the folder on Google Drive...");
                    sender.spawn_oneshot_command(move || {
                        CmdMsg::OpenUrl(
                            remote::drive_folder_url(&cfg, &job).map_err(|e| format!("{e:#}")),
                        )
                    });
                }
            }
            AppMsg::ViewLog => {
                if let Some(job) = self.selected_job() {
                    dialogs::log_viewer::open(window, &self.paths, job);
                }
            }
            AppMsg::AlertAction => {
                let Some(id) = self.selected.clone() else {
                    return;
                };
                let view = self.views.get(&id);
                if let Some(b) = self.store().blocked(&id) {
                    if b.reason == BlockReason::UnsafeLocalPath {
                        // Only choosing a different folder resolves this one.
                        sender.input(AppMsg::EditJob);
                    } else {
                        sender.input(AppMsg::StartReview(id, b.reason.recovery_kind()));
                    }
                } else if view.is_some_and(|v| v.status == JobStatus::AuthExpired) {
                    let remote = self.cfg.job(&id).map(|j| j.remote.clone());
                    sender.input(AppMsg::Reauthorize(remote));
                } else if view.is_some_and(|v| v.stalled) {
                    sender.input(AppMsg::RestartNow);
                }
            }
            AppMsg::OpenSettings => dialogs::settings::open(
                window,
                &self.cfg.settings,
                &self.paths,
                &self.exe,
                self.tray.is_some(),
                sender.input_sender().clone(),
            ),
            AppMsg::SettingsSaved(settings, autostart) => {
                self.cfg.settings = *settings;
                let result = self
                    .save_config()
                    .and_then(|_| {
                        sysinfo::set_autostart(&self.paths, autostart, &self.exe)
                            .map_err(|e| format!("{e:#}"))
                    })
                    .and_then(|_| {
                        self.units()
                            .reconcile(&self.cfg)
                            .map_err(|e| format!("{e:#}"))
                    });
                match result {
                    Ok(()) => toast("Settings saved"),
                    Err(e) => ui::error_dialog(window, "Could not apply settings", &e),
                }
            }
            AppMsg::ManageRemotes => dialogs::remote_setup::open(
                window,
                &self.cfg,
                dialogs::remote_setup::Mode::New,
                sender.input_sender().clone(),
            ),
            AppMsg::Reauthorize(remote) => dialogs::remote_setup::open(
                window,
                &self.cfg,
                remote.map_or(
                    dialogs::remote_setup::Mode::New,
                    dialogs::remote_setup::Mode::Reauth,
                ),
                sender.input_sender().clone(),
            ),
            AppMsg::RemoteAuthorized(name) => {
                toast(&format!("Remote \"{name}\" authorized"));
                // Retry jobs on that remote that were failing on authorization.
                let ids: Vec<String> = self
                    .cfg
                    .jobs
                    .iter()
                    .filter(|j| {
                        j.remote == name
                            && self
                                .views
                                .get(&j.id)
                                .is_some_and(|v| v.status == JobStatus::AuthExpired)
                    })
                    .map(|j| j.id.clone())
                    .collect();
                for id in ids {
                    let _ = self.start_sync(&id);
                }
            }
            AppMsg::OpenAbout => dialogs::about::open(
                window,
                &self.cfg,
                self.rclone_version.as_deref(),
                self.tray.is_some(),
                &self.paths,
            ),
            AppMsg::WatchFired(id) => {
                let allowed =
                    self.may_sync(&id).is_ok() && self.store().load(&id).baseline_established;
                if allowed && self.followups.on_trigger(&id, self.running(&id)) {
                    if let Err(e) = self.start_sync(&id) {
                        eprintln!("watch trigger for {id}: {e}");
                    }
                }
            }
            AppMsg::WatchProblem(id, text) => {
                self.watch_problems.insert(id, text);
            }
            AppMsg::ShowWindow => {
                root.set_visible(true);
                root.present();
            }
            AppMsg::Quit => {
                if let Some(t) = self.tray.take() {
                    t.shutdown().wait();
                }
                relm4::main_application().quit();
            }
        }
    }

    fn render(&self, w: &mut AppWidgets, sender: &ComponentSender<Self>) {
        self.hide_on_close
            .set(self.tray.is_some() && self.cfg.settings.close_to_tray);

        // System banner: problems that affect everything.
        let mut problems = Vec::new();
        if let Some(p) = &self.startup_problem {
            problems.push(p.clone());
        }
        if let Some(e) = &self.systemd_error {
            problems.push(format!("systemd user manager unavailable: {e}"));
        }
        if let Some(e) = &self.tray_error {
            problems.push(if sysinfo::is_gnome() {
                format!("No system tray available ({e}). On GNOME install and enable the AppIndicator extension (package gnome-shell-extension-appindicator). Until then, closing this window quits the app and stops file watching.")
            } else {
                format!("No system tray available ({e}). Closing this window quits the app and stops file watching.")
            });
        }
        w.sys_banner.set_visible(!problems.is_empty());
        w.sys_banner_text.set_label(&problems.join("\n\n"));

        // Sidebar.
        if self.list_dirty {
            ui::clear_list(&w.job_list);
            w.job_rows.clear();
            for job in &self.cfg.jobs {
                let icon = gtk::Image::from_icon_name("content-loading-symbolic");
                let name = gtk::Label::builder()
                    .label(job.display_label())
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .build();
                name.add_css_class("heading");
                let status = gtk::Label::builder()
                    .label("Checking...")
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .build();
                status.add_css_class("dim-label");
                status.add_css_class("caption");
                let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
                text.append(&name);
                text.append(&status);
                let hb = gtk::Box::builder()
                    .spacing(10)
                    .margin_start(8)
                    .margin_end(8)
                    .margin_top(6)
                    .margin_bottom(6)
                    .build();
                hb.append(&icon);
                hb.append(&text);
                let row = gtk::ListBoxRow::builder().child(&hb).build();
                row.set_widget_name(&job.id);
                w.job_list.append(&row);
                w.job_rows.insert(job.id.clone(), (row, icon, status));
            }
        }
        for (id, (row, icon, status)) in &w.job_rows {
            match self.views.get(id) {
                Some(v) => {
                    icon.set_icon_name(Some(v.status.icon_name()));
                    ui::set_status_class(icon, ui::css_class_for(v.status));
                    status.set_label(&if v.running {
                        v.headline.clone()
                    } else {
                        v.status.label().to_string()
                    });
                }
                None => status.set_label("Checking..."),
            }
            if self.selected.as_deref() == Some(id) && !row.is_selected() {
                w.job_list.select_row(Some(row));
            }
        }

        // Main area.
        let Some(job) = self.selected_job() else {
            w.stack.set_visible_child_name("empty");
            return;
        };
        w.stack.set_visible_child_name("job");
        let d = &w.d;
        let view = self.views.get(&job.id);
        let paused = self.store().is_paused(&job.id);
        d.title.set_label(job.display_label());
        d.subtitle.set_label(&format!(
            "{}  \u{21c4}  {}",
            job.local_path.display(),
            job.remote_spec()
        ));

        let (status, headline, detail) = match view {
            Some(v) => (Some(v.status), v.headline.clone(), v.detail.clone()),
            None => (None, "Checking status...".into(), String::new()),
        };
        if let Some(s) = status {
            d.status_icon.set_icon_name(Some(s.icon_name()));
            ui::set_status_class(&d.status_icon, ui::css_class_for(s));
            ui::set_status_class(&d.headline, ui::css_class_for(s));
        }
        d.headline.set_label(&headline);
        d.detail.set_label(&detail);
        d.detail.set_visible(!detail.is_empty());

        // Alert box with the one action that resolves the current problem.
        let block = view.and_then(|v| v.block.clone());
        // While a run is in progress (typically the initial sync or a re-baseline that
        // will lift the block), show its progress instead of the block banner.
        let block_banner = block.as_ref().filter(|_| !view.is_some_and(|v| v.running));
        let alert: Option<(String, String, &str, bool)> = if let Some(b) = block_banner {
            let button = b.reason.action_label();
            Some((
                b.reason.title().to_string(),
                format!("{}\n\n{}", b.message, b.reason.advice()),
                button,
                true,
            ))
        } else if view.is_some_and(|v| v.status == JobStatus::AuthExpired) {
            Some((
                "Google authorization expired".into(),
                format!(
                    "rclone can no longer access \"{}\". Re-authorize it in your browser.",
                    job.remote
                ),
                "Re-authorize...",
                true,
            ))
        } else if view.is_some_and(|v| v.stalled) {
            Some((
                "The sync is not making progress".into(),
                format!(
                    "No transfer progress for {} minutes.",
                    self.cfg.settings.stall_timeout_minutes
                ),
                "Restart Now",
                false,
            ))
        } else {
            None
        };
        d.alert.set_visible(alert.is_some());
        if let Some((title, text, button, error)) = alert {
            d.alert_title.set_label(&title);
            d.alert_text.set_label(&text);
            d.alert_button.set_label(button);
            if error {
                d.alert.add_css_class("error");
            } else {
                d.alert.remove_css_class("error");
            }
        }

        // Facts.
        let running = view.is_some_and(|v| v.running);
        d.f_last
            .set_label(&format_time(view.and_then(|v| v.last_success)));
        d.f_next.set_label(&if paused {
            "Paused".to_string()
        } else if running {
            "Running now".to_string()
        } else if block.is_some() {
            "Waiting for review".to_string()
        } else {
            match view.and_then(|v| v.next_run) {
                Some(t) => format_time(Some(t)),
                None if view.is_some_and(|v| !v.timer_enabled) => "Timer inactive".into(),
                None => "Not scheduled".into(),
            }
        });
        let stats = view.and_then(|v| v.stats.as_ref());
        match stats.filter(|_| running) {
            Some(s) => {
                d.f_speed.set_label(&format!("{}/s", human_bytes(s.speed)));
                let eta = s
                    .eta
                    .map(|e| format!(", ETA {}", human_duration(e)))
                    .unwrap_or_default();
                d.f_progress.set_label(&format!(
                    "{}/{} files, {} of {}{eta}",
                    s.transfers,
                    s.total_transfers,
                    human_bytes(s.bytes as f64),
                    human_bytes(s.total_bytes as f64)
                ));
            }
            None => {
                d.f_speed.set_label(if running {
                    "Starting..."
                } else {
                    "Not syncing"
                });
                d.f_progress.set_label(if running {
                    "Comparing listings..."
                } else {
                    "Not syncing"
                });
            }
        }
        let failures = view.map(|v| v.state.consecutive_failures).unwrap_or(0);
        d.f_errors.set_label(
            &match (running, view.map(|v| v.errors).unwrap_or(0), failures) {
                (true, e, _) => format!("{e} in this run"),
                (false, _, 0) => "None".into(),
                (false, _, n) => {
                    format!("{n} failed run{} in a row", if n == 1 { "" } else { "s" })
                }
            },
        );
        d.f_watch.set_label(&if !job.watch_enabled {
            "Off (timer only)".to_string()
        } else if let Some(p) = self.watch_problems.get(&job.id) {
            format!("Problem: {p}")
        } else if let Some(wt) = self.watchers.get(&job.id) {
            let pending = if self.followups.is_pending(&job.id) {
                ", follow-up run queued"
            } else {
                ""
            };
            format!(
                "Watching {} folders, {}s debounce{pending}",
                wt.watched_dir_count(),
                job.debounce_secs
            )
        } else {
            "Not running (local folder missing?)".into()
        });

        // Buttons.
        d.sync_btn
            .set_sensitive(!running && block.is_none() && !paused);
        d.dry_btn.set_sensitive(!running);
        if paused {
            d.pause_btn
                .set_content("Resume", "media-playback-start-symbolic");
        } else {
            d.pause_btn
                .set_content("Pause", "media-playback-pause-symbolic");
        }
        d.stop_btn.set_sensitive(running);
        d.restart_btn.set_sensitive(running);

        // Live transfers.
        ui::clear_list(&d.transfers);
        if let Some(s) = stats.filter(|_| running) {
            for t in &s.transferring {
                let name = gtk::Label::builder()
                    .label(&t.name)
                    .xalign(0.0)
                    .hexpand(true)
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .build();
                let bar = gtk::ProgressBar::builder()
                    .fraction((t.percentage as f64 / 100.0).clamp(0.0, 1.0))
                    .valign(gtk::Align::Center)
                    .width_request(140)
                    .build();
                let eta = t
                    .eta
                    .map(|e| format!(", {}", human_duration(e)))
                    .unwrap_or_default();
                let info = gtk::Label::new(Some(&format!(
                    "{}%  {}/s{eta}",
                    t.percentage,
                    human_bytes(t.speed)
                )));
                info.add_css_class("dim-label");
                info.add_css_class("numeric");
                let hb = gtk::Box::builder()
                    .spacing(12)
                    .margin_start(10)
                    .margin_end(10)
                    .margin_top(6)
                    .margin_bottom(6)
                    .build();
                hb.append(&name);
                hb.append(&bar);
                hb.append(&info);
                d.transfers.append(&hb);
            }
        }
        let tail = view.map(|v| v.log_tail.join("\n")).unwrap_or_default();
        d.log_tail
            .set_visible(running && stats.is_none() && !tail.is_empty());
        d.log_tail.set_label(&tail);

        // Recent activity: files from the running sync, else the run history.
        ui::clear_list(&d.recent);
        let transferred = view.map(|v| v.transferred.as_slice()).unwrap_or_default();
        d.recent_box.set_visible(running);
        if running {
            for t in transferred.iter().take(30) {
                let row = adw::ActionRow::builder()
                    .title(gtk::glib::markup_escape_text(&t.name).as_str())
                    .subtitle(if t.error.is_empty() {
                        human_bytes(t.size as f64)
                    } else {
                        format!("Error: {}", t.error)
                    })
                    .build();
                row.add_prefix(&gtk::Image::from_icon_name(if t.error.is_empty() {
                    "emblem-ok-symbolic"
                } else {
                    "dialog-error-symbolic"
                }));
                d.recent.append(&row);
            }
        }
        ui::clear_list(&d.history);
        if let Some(v) = view {
            for r in v
                .state
                .history
                .iter()
                .rev()
                .take(if running { 5 } else { 15 })
            {
                let (icon, word) = match r.outcome {
                    Outcome::Success => ("emblem-ok-symbolic", "succeeded"),
                    Outcome::Failed => ("dialog-error-symbolic", "failed"),
                    Outcome::Skipped => (
                        "media-skip-forward-symbolic",
                        "skipped (another run held the lock)",
                    ),
                    Outcome::Cancelled => ("process-stop-symbolic", "was stopped"),
                };
                let mut sub = format!(
                    "{} \u{2022} {} \u{2022} {}",
                    r.finished.format("%a %b %e %H:%M"),
                    r.origin,
                    word
                );
                if r.copies + r.deletes > 0 {
                    sub.push_str(&format!(
                        " \u{2022} {} copies, {} deletes",
                        r.copies, r.deletes
                    ));
                }
                if let Some(i) = &r.issue {
                    sub.push_str(&format!("\n{}: {}", i.title(), i.message()));
                }
                let row = adw::ActionRow::builder()
                    .title(r.kind.label())
                    .subtitle(gtk::glib::markup_escape_text(&sub).as_str())
                    .subtitle_lines(3)
                    .build();
                let img = gtk::Image::from_icon_name(icon);
                if r.outcome == Outcome::Failed {
                    img.add_css_class("status-error");
                }
                row.add_prefix(&img);
                d.history.append(&row);
            }
        }
        let _ = sender;
    }
}

fn fact(grid: &gtk::Grid, row: i32, col: i32, name: &str) -> gtk::Label {
    let n = ui::dim_label(name);
    n.add_css_class("caption");
    let v = gtk::Label::builder()
        .label("...")
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build();
    v.add_css_class("fact-value");
    let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
    b.set_hexpand(true);
    b.append(&n);
    b.append(&v);
    grid.attach(&b, col, row, 1, 1);
    v
}

fn button(label: &str, icon: &str, tx: &relm4::Sender<AppMsg>, msg: fn() -> AppMsg) -> gtk::Button {
    let content = adw::ButtonContent::builder()
        .label(label)
        .icon_name(icon)
        .build();
    let b = gtk::Button::builder().child(&content).build();
    let tx = tx.clone();
    b.connect_clicked(move |_| tx.emit(msg()));
    b
}

/// gtk::Button whose label/icon can be changed later (ButtonContent child).
trait ContentButton {
    fn set_content(&self, label: &str, icon: &str);
}

impl ContentButton for gtk::Button {
    fn set_content(&self, label: &str, icon: &str) {
        if let Some(c) = self.child().and_downcast::<adw::ButtonContent>() {
            c.set_label(label);
            c.set_icon_name(icon);
        }
    }
}

fn section(title: &str, child: &impl IsA<gtk::Widget>) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
    b.append(&ui::heading(title));
    b.append(child);
    b
}

fn boxed_list(placeholder: &str) -> gtk::ListBox {
    let l = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    l.add_css_class("boxed-list");
    let p = ui::dim_label(placeholder);
    p.set_margin_top(12);
    p.set_margin_bottom(12);
    p.set_halign(gtk::Align::Center);
    l.set_placeholder(Some(&p));
    l
}

impl Component for App {
    type CommandOutput = CmdMsg;
    type Input = AppMsg;
    type Output = ();
    type Init = bool;
    type Root = adw::ApplicationWindow;
    type Widgets = AppWidgets;

    fn init_root() -> Self::Root {
        adw::ApplicationWindow::builder()
            .title("Google Drive Sync for Linux")
            .default_width(1040)
            .default_height(760)
            .build()
    }

    fn init(hidden: bool, root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let tx = sender.input_sender().clone();
        let exe = crate::current_exe();
        let mut startup_problem = None;
        let paths = AppPaths::discover().expect("home directory");
        if let Err(e) = paths.ensure() {
            startup_problem = Some(format!("Cannot create app directories: {e}"));
        }
        let cfg = match AppConfig::load(&paths) {
            Ok(c) => c,
            Err(e) => {
                // Keep the broken file for the user; never overwrite it silently.
                let backup = paths.config_file.with_extension(format!(
                    "toml.broken-{}",
                    Local::now().format("%Y%m%d%H%M%S")
                ));
                let _ = std::fs::rename(&paths.config_file, &backup);
                startup_problem = Some(format!("The configuration could not be read ({e:#}). It was moved to {} and defaults are in use.", backup.display()));
                AppConfig::default()
            }
        };
        let ui_lock = FileLock::try_exclusive(&paths.ui_lock_file())
            .ok()
            .flatten();

        // Window chrome.
        let header = adw::HeaderBar::new();
        let add_btn = gtk::Button::from_icon_name("list-add-symbolic");
        add_btn.set_tooltip_text(Some("Add Sync Job"));
        {
            let tx = tx.clone();
            add_btn.connect_clicked(move |_| tx.emit(AppMsg::NewJob));
        }
        header.pack_start(&add_btn);
        let menu = gtk::gio::Menu::new();
        menu.append(Some("Google Drive Remotes..."), Some("win.remotes"));
        menu.append(Some("Preferences"), Some("win.settings"));
        menu.append(Some("Pause All"), Some("win.pause-all"));
        menu.append(Some("Resume All"), Some("win.resume-all"));
        menu.append(Some("About"), Some("win.about"));
        menu.append(Some("Quit"), Some("win.quit"));
        let menu_btn = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .build();
        header.pack_end(&menu_btn);
        for (name, msg) in [
            ("remotes", (|| AppMsg::ManageRemotes) as fn() -> AppMsg),
            ("settings", || AppMsg::OpenSettings),
            ("pause-all", || AppMsg::PauseAll),
            ("resume-all", || AppMsg::ResumeAll),
            ("about", || AppMsg::OpenAbout),
            ("quit", || AppMsg::Quit),
        ] {
            let action = gtk::gio::SimpleAction::new(name, None);
            let tx = tx.clone();
            action.connect_activate(move |_, _| tx.emit(msg()));
            root.add_action(&action);
        }
        let quit_shortcut = gtk::gio::SimpleAction::new("close", None);
        {
            let root = root.clone();
            quit_shortcut.connect_activate(move |_, _| {
                root.close();
            });
        }
        root.add_action(&quit_shortcut);
        relm4::main_application().set_accels_for_action("win.close", &["<Control>w"]);
        relm4::main_application().set_accels_for_action("win.quit", &["<Control>q"]);

        // Sidebar.
        let job_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .build();
        job_list.add_css_class("navigation-sidebar");
        job_list.add_css_class("job-list");
        {
            let tx = tx.clone();
            job_list.connect_row_selected(move |_, row| {
                if let Some(row) = row {
                    tx.emit(AppMsg::Select(row.widget_name().to_string()));
                }
            });
        }
        let sidebar_scroll = gtk::ScrolledWindow::builder()
            .child(&job_list)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let new_job_btn = button("Add Sync Job", "list-add-symbolic", &tx, || AppMsg::NewJob);
        new_job_btn.set_margin_start(8);
        new_job_btn.set_margin_end(8);
        new_job_btn.set_margin_bottom(8);
        let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 6);
        sidebar.set_width_request(250);
        sidebar.append(&sidebar_scroll);
        sidebar.append(&new_job_btn);

        // Dashboard.
        let title = gtk::Label::builder().xalign(0.0).wrap(true).build();
        title.add_css_class("title-1");
        let subtitle = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .selectable(true)
            .build();
        subtitle.add_css_class("dim-label");
        subtitle.add_css_class("mono");
        let status_icon = gtk::Image::builder()
            .pixel_size(32)
            .icon_name("content-loading-symbolic")
            .build();
        let headline = gtk::Label::builder().xalign(0.0).wrap(true).build();
        headline.add_css_class("title-3");
        let detail = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .selectable(true)
            .build();
        let status_text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        status_text.append(&headline);
        status_text.append(&detail);
        let status_box = gtk::Box::builder().spacing(12).build();
        status_box.append(&status_icon);
        status_box.append(&status_text);

        let alert_title = ui::heading("");
        let alert_text = ui::label("");
        alert_text.set_selectable(true);
        let alert_button = gtk::Button::builder().halign(gtk::Align::Start).build();
        alert_button.add_css_class("suggested-action");
        alert_button.add_css_class("pill");
        {
            let tx = tx.clone();
            alert_button.connect_clicked(move |_| tx.emit(AppMsg::AlertAction));
        }
        let alert = gtk::Box::new(gtk::Orientation::Vertical, 8);
        alert.add_css_class("alert-box");
        alert.append(&alert_title);
        alert.append(&alert_text);
        alert.append(&alert_button);
        alert.set_visible(false);

        let grid = gtk::Grid::builder()
            .column_spacing(24)
            .row_spacing(12)
            .column_homogeneous(true)
            .build();
        let f_last = fact(&grid, 0, 0, "Last successful sync");
        let f_next = fact(&grid, 0, 1, "Next scheduled run");
        let f_speed = fact(&grid, 0, 2, "Current speed");
        let f_progress = fact(&grid, 1, 0, "Progress");
        let f_errors = fact(&grid, 1, 1, "Errors");
        let f_watch = fact(&grid, 1, 2, "File watcher");

        let sync_btn = button("Sync Now", "emblem-synchronizing-symbolic", &tx, || {
            AppMsg::SyncNow
        });
        sync_btn.add_css_class("suggested-action");
        let dry_btn = button("Dry Run", "system-search-symbolic", &tx, || AppMsg::DryRun);
        let pause_btn = button("Pause", "media-playback-pause-symbolic", &tx, || {
            AppMsg::TogglePause
        });
        let stop_btn = button("Stop", "process-stop-symbolic", &tx, || AppMsg::StopRun);
        let restart_btn = button("Restart", "view-refresh-symbolic", &tx, || {
            AppMsg::RestartNow
        });
        let actions1 = gtk::Box::builder().spacing(8).build();
        for b in [&sync_btn, &dry_btn, &pause_btn, &stop_btn, &restart_btn] {
            actions1.append(b);
        }
        let actions2 = gtk::Box::builder().spacing(8).build();
        let delete_btn = button("Delete", "user-trash-symbolic", &tx, || AppMsg::DeleteJob);
        delete_btn.add_css_class("destructive-action");
        for b in [
            button("Exclusions...", "view-list-symbolic", &tx, || {
                AppMsg::EditFilters
            }),
            button("Edit Job...", "document-edit-symbolic", &tx, || {
                AppMsg::EditJob
            }),
            button("Open Folder", "folder-open-symbolic", &tx, || {
                AppMsg::OpenLocal
            }),
            button("Open in Drive", "web-browser-symbolic", &tx, || {
                AppMsg::OpenRemote
            }),
            button("View Log", "text-x-generic-symbolic", &tx, || {
                AppMsg::ViewLog
            }),
            delete_btn,
        ] {
            actions2.append(&b);
        }
        let actions = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .column_spacing(8)
            .row_spacing(8)
            .max_children_per_line(2)
            .build();
        actions.append(&actions1);
        actions.append(&actions2);

        let transfers = boxed_list("No active transfers");
        let log_tail = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .selectable(true)
            .build();
        log_tail.add_css_class("mono");
        log_tail.add_css_class("dim-label");
        log_tail.set_visible(false);
        let transfers_box = section("Live Transfers", &transfers);
        transfers_box.append(&log_tail);
        let recent = boxed_list("Nothing transferred yet in this run");
        let recent_box = section("Completed in This Run", &recent);
        let history = boxed_list("No runs yet");
        let history_box = section("Run History", &history);

        let dash = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();
        let titles = gtk::Box::new(gtk::Orientation::Vertical, 4);
        titles.append(&title);
        titles.append(&subtitle);
        for wdg in [
            titles.upcast_ref::<gtk::Widget>(),
            status_box.upcast_ref(),
            alert.upcast_ref(),
            grid.upcast_ref(),
            actions.upcast_ref(),
            transfers_box.upcast_ref(),
            recent_box.upcast_ref(),
            history_box.upcast_ref(),
        ] {
            dash.append(wdg);
        }
        let clamp = adw::Clamp::builder().maximum_size(900).child(&dash).build();
        let dash_scroll = gtk::ScrolledWindow::builder()
            .child(&clamp)
            .vexpand(true)
            .hexpand(true)
            .build();

        let empty_btn = button("Add Sync Job", "list-add-symbolic", &tx, || AppMsg::NewJob);
        empty_btn.add_css_class("suggested-action");
        empty_btn.add_css_class("pill");
        empty_btn.set_halign(gtk::Align::Center);
        let empty = adw::StatusPage::builder()
            .icon_name("folder-remote-symbolic")
            .title("No Sync Jobs Yet")
            .description("A sync job keeps a local folder and a Google Drive folder in sync both ways. You can exclude single files and folders, not just whole top-level folders.")
            .child(&empty_btn)
            .build();

        let stack = gtk::Stack::new();
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&dash_scroll, Some("job"));

        let sys_banner_text = ui::label("");
        let sys_banner = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sys_banner.add_css_class("alert-box");
        sys_banner.set_margin_start(12);
        sys_banner.set_margin_end(12);
        sys_banner.set_margin_top(12);
        sys_banner.append(&sys_banner_text);
        sys_banner.set_visible(false);

        let main_area = gtk::Box::new(gtk::Orientation::Vertical, 0);
        main_area.append(&sys_banner);
        main_area.append(&stack);
        let panes = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        panes.append(&sidebar);
        panes.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        panes.append(&main_area);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&header);
        content.append(&panes);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&content));
        root.set_content(Some(&toasts));

        // Tray.
        let (tray, tray_error) = match tray::spawn(tx.clone()) {
            Ok(h) => (Some(h), None),
            Err(e) => (None, Some(e)),
        };

        // Closing hides to the tray when one exists.
        let hide_on_close = Rc::new(Cell::new(false));
        {
            let hide = hide_on_close.clone();
            root.connect_close_request(move |w| {
                if hide.get() {
                    w.set_visible(false);
                    gtk::glib::Propagation::Stop
                } else {
                    gtk::glib::Propagation::Proceed
                }
            });
        }
        // Launching the app again (or the first activation unless --hidden) shows the window.
        {
            let first = Cell::new(true);
            let root = root.clone();
            relm4::main_application().connect_activate(move |_| {
                if first.replace(false) && hidden {
                    return;
                }
                root.set_visible(true);
                root.present();
            });
        }

        // Periodic tick.
        {
            let tx = tx.clone();
            gtk::glib::timeout_add_local(Duration::from_secs(1), move || {
                tx.emit(AppMsg::Tick);
                gtk::glib::ControlFlow::Continue
            });
        }

        // Startup work: rclone version and regenerating units (the binary may have moved).
        {
            let cfg = cfg.clone();
            let paths = paths.clone();
            let exe = exe.clone();
            sender.spawn_oneshot_command(move || {
                let version = match rclone_version(&cfg.settings.rclone_binary) {
                    Ok(((maj, min, _), line)) if (maj, min) < MIN_BISYNC_VERSION => Err(format!(
                        "{line} is too old: bisync needs rclone {}.{} or newer.",
                        MIN_BISYNC_VERSION.0, MIN_BISYNC_VERSION.1
                    )),
                    Ok((_, line)) => Ok(line),
                    Err(e) => Err(format!(
                        "rclone not found at {}: {e:#}",
                        cfg.settings.rclone_binary.display()
                    )),
                };
                let units = UnitManager {
                    paths: &paths,
                    exe: &exe,
                };
                let reconcile = units
                    .reconcile(&cfg)
                    .map_err(|e| format!("{e:#}"))
                    .and_then(|_| {
                        let store = StateStore::new(&paths);
                        for job in &cfg.jobs {
                            // Jobs created before the mount check existed may point at
                            // an rclone/FUSE mount; stop them with an explanation.
                            if let Some(reason) = sysinfo::unsafe_local_folder(&job.local_path) {
                                let already = store
                                    .blocked(&job.id)
                                    .is_some_and(|b| b.reason == BlockReason::UnsafeLocalPath);
                                if !already {
                                    store
                                        .block(&job.id, BlockReason::UnsafeLocalPath, &reason)
                                        .map_err(|e| format!("{e:#}"))?;
                                }
                            }
                            units
                                .apply_timer_state(job, store.is_paused(&job.id))
                                .map_err(|e| format!("{e:#}"))?;
                        }
                        Ok(())
                    });
                CmdMsg::Startup { version, reconcile }
            });
        }

        let mut model = App {
            selected: cfg.jobs.first().map(|j| j.id.clone()),
            paths,
            exe,
            cfg,
            views: HashMap::new(),
            watchdog: Watchdog::default(),
            followups: FollowUpQueue::default(),
            watchers: HashMap::new(),
            watch_problems: HashMap::new(),
            tray,
            tray_error,
            poll_in_flight: false,
            last_poll: None,
            force_poll: true,
            systemd_error: None,
            startup_problem,
            rclone_version: None,
            list_dirty: true,
            hide_on_close,
            setup_windows: HashMap::new(),
            handoff: WindowHandoff::default(),
            review_windows: HashMap::new(),
            _ui_lock: ui_lock,
        };
        model.sync_watchers(&sender);

        let mut widgets = AppWidgets {
            toasts,
            job_list,
            job_rows: HashMap::new(),
            stack,
            sys_banner,
            sys_banner_text,
            d: Dashboard {
                title,
                subtitle,
                status_icon,
                headline,
                detail,
                alert,
                alert_title,
                alert_text,
                alert_button,
                f_last,
                f_next,
                f_speed,
                f_progress,
                f_errors,
                f_watch,
                sync_btn,
                dry_btn,
                pause_btn,
                stop_btn,
                restart_btn,
                transfers,
                log_tail,
                recent_box,
                recent,
                history,
            },
        };
        model.render(&mut widgets, &sender);
        model.list_dirty = false;
        model.update_tray();
        ComponentParts { model, widgets }
    }

    fn update_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        msg: Self::Input,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        self.update_inner(msg, &sender, widgets, root);
        self.render(widgets, &sender);
        self.list_dirty = false;
        self.update_tray();
    }

    fn update_cmd_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        msg: Self::CommandOutput,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        let window: &gtk::Window = root.upcast_ref();
        match msg {
            CmdMsg::Polled(result) => {
                self.poll_in_flight = false;
                self.systemd_error = result.error.clone();
                let mut observations = result.observations;
                let now = Local::now();
                let jobs = self.cfg.jobs.clone();
                let mut alerts = Vec::new();
                for job in &jobs {
                    let obs = observations.remove(&job.id).unwrap_or_default();
                    let (view, mut a) = self.watchdog.evaluate(job, &self.cfg.settings, obs, now);
                    alerts.append(&mut a);
                    let running = view.running;
                    let auto_ok = view.block.is_none() && view.status != JobStatus::Paused;
                    self.views.insert(job.id.clone(), view);
                    if self.followups.take_ready(&job.id, running) && auto_ok {
                        if let Err(e) = self.start_sync(&job.id) {
                            eprintln!("follow-up run for {}: {e}", job.id);
                        }
                    }
                }
                self.views.retain(|id, _| jobs.iter().any(|j| &j.id == id));
                for a in alerts {
                    self.handle_alert(a, widgets);
                }
            }
            CmdMsg::Startup { version, reconcile } => {
                let mut problems = Vec::new();
                match version {
                    Ok(v) => self.rclone_version = Some(v),
                    Err(e) => problems.push(e),
                }
                if let Err(e) = reconcile {
                    problems.push(format!("Could not update systemd units: {e}"));
                }
                if !problems.is_empty() {
                    let mut all: Vec<String> = self.startup_problem.take().into_iter().collect();
                    all.extend(problems);
                    self.startup_problem = Some(all.join("\n"));
                }
                self.force_poll = true;
            }
            CmdMsg::JobSetupDone {
                job_id,
                is_new,
                result,
            } => {
                let editor = self.setup_windows.remove(&job_id);
                match result {
                    Ok(()) if is_new => {
                        // Same window: loading page, then the initial review.
                        self.show_review(&job_id, RunKind::ResyncDryRun, editor, window, &sender);
                    }
                    Ok(()) => {
                        if let Some(w) = editor {
                            w.close();
                        }
                        widgets.toasts.add_toast(adw::Toast::new("Job saved"));
                    }
                    Err(e) => {
                        if let Some(w) = editor {
                            w.close();
                        }
                        ui::error_dialog(
                            window,
                            "The job was saved, but its systemd units could not be set up",
                            &e,
                        );
                    }
                }
            }
            CmdMsg::OpenUrl(Ok(url)) => {
                if let Err(e) = ui::open_uri(&url) {
                    widgets.toasts.add_toast(adw::Toast::new(&e));
                }
            }
            CmdMsg::OpenUrl(Err(e)) => {
                ui::error_dialog(window, "Could not open the Drive folder", &e)
            }
            CmdMsg::Toast(t) => widgets.toasts.add_toast(adw::Toast::new(&t)),
            CmdMsg::Error(h, b) => ui::error_dialog(window, &h, &b),
        }
        self.render(widgets, &sender);
        self.list_dirty = false;
        self.update_tray();
    }
}
