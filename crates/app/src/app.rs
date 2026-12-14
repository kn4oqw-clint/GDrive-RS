//! Main window: sidebar navigation (Overview, sync folders, Activity, accounts,
//! settings), the content pages, the background task strip, and the coordination
//! logic (polling, watchdog alerts, file watchers, follow-up runs, previews, tray).
//!
//! Nothing here blocks the GTK thread: systemctl calls run on worker threads and
//! previews run in the app-owned PreviewManager, so the window stays usable.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use chrono::Local;
use gdrive_sync_core::config::{AppConfig, GlobalSettings, Job};
use gdrive_sync_core::filters::{FilterMatcher, FilterMode, FilterRule};
use gdrive_sync_core::preview::{
    display_state, input_revision, job_gates, rollup, row_action, DisplayState, GateInput,
    JobGates, RowAction,
};
use gdrive_sync_core::rc::{human_bytes, human_duration, Direction, TransferredItem, Transferring};
use gdrive_sync_core::rclone::{rclone_version, RunKind, MIN_BISYNC_VERSION};
use gdrive_sync_core::state::{Block, BlockReason, FileLock, Outcome, RunRecord, StateStore};
use gdrive_sync_core::status::{overall, Alert, JobStatus, JobView, Watchdog};
use gdrive_sync_core::units::UnitManager;
use gdrive_sync_core::watcher::{FollowUpQueue, JobWatcher, WatchProblem};
use gdrive_sync_core::{remote, sysinfo, AppPaths, APP_ID};
use relm4::{adw, gtk, Component, ComponentParts, ComponentSender, RelmApp};

use crate::choose::ChoosePage;
use crate::dialogs::review::ReviewWindow;
use crate::inventory::{InvEvent, Loader as InventoryLoader};
use crate::poll::{self, PollResult};
use crate::preview::{Notice, PreviewEvent, PreviewManager, TaskState};
use crate::tray::{self, TrayHandle};
use crate::ui::{self, format_time, StatusRow};
use crate::{dialogs, notify};
use gdrive_sync_core::inventory::{outside_selection, Selection};

/// Visible name in the header. The binary, desktop ID and paths keep their names.
pub const DISPLAY_NAME: &str = "GDrive RS";

pub fn run(hidden: bool) {
    let app = RelmApp::new(APP_ID)
        .with_args(Vec::new())
        .visible_on_activate(false);
    relm4::set_global_css(ui::CSS);
    app.run::<App>(hidden);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Page {
    Overview,
    Job(String),
    Activity,
}

#[derive(Debug)]
pub enum AppMsg {
    Tick,
    Navigate(Page),
    NavigateBack,
    NewJob,
    EditJob,
    /// A job from the editor (job, is_new). The editor has already closed.
    JobSaved(Box<Job>, bool),
    DeleteJob,
    DeleteConfirmed(String),
    EditFilters,
    FiltersSaved(String, FilterMode, Vec<FilterRule>),
    /// Open Choose folders for a job (job id, first sync rather than Exclusions).
    OpenChoose(String, bool),
    /// A batch from the background inventory (job id, generation, event).
    Inventory(String, u64, InvEvent),
    ChooseConfirm(String),
    /// Confirmed after a warning that rules which can't round-trip get replaced.
    ChooseConfirmReplacing(String),
    ChooseBack(String),
    ChooseRefresh(String),
    ChooseAdvanced(String),
    SyncNow,
    DryRun,
    TogglePause,
    StopRun,
    RestartNow,
    OpenLocal,
    OpenRemote,
    ViewLogFor(String),
    /// The banner's action for a job: review, reconnect, restart, retry or cancel.
    AlertAction(String),
    /// Run a job action for a specific job (row and header menus).
    ForJob(String, Box<AppMsg>),
    /// The inline action of an overview row.
    RowAction(String),
    /// Activity, optionally scoped to one job.
    ShowActivity(Option<String>),
    DismissTrayNotice,
    /// The empty state's single next step.
    EmptyAction,
    /// Open the job's preview of this kind, starting one if there is no usable one.
    StartReview(String, RunKind),
    /// Confirm the preview with this generation (job id, generation).
    ReviewConfirmed(String, u64),
    Preview(PreviewEvent),
    PreviewRetry(String, u64),
    OpenPreview(String),
    CancelPreview(String),
    RerunPreview(String),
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
    /// Quit from the window: explains what keeps running first.
    QuitRequested,
    Quit,
}

#[derive(Debug)]
pub enum CmdMsg {
    Polled(Box<PollResult>),
    Startup {
        version: Result<String, String>,
        reconcile: Result<(), String>,
        /// Whether rclone has any remote configured (None if it could not be read).
        remotes: Option<bool>,
    },
    OpenUrl(Result<String, String>),
    /// Units written, daemon reloaded and timer applied for a saved job.
    JobSetupDone {
        job_id: String,
        needs_review: bool,
        result: Result<(), String>,
    },
    /// A background systemctl action finished: an optional toast, or an error.
    UnitsDone(Result<Option<String>, (String, String)>),
    JobRemoved(String, Result<(), String>),
}

pub struct App {
    paths: AppPaths,
    exe: PathBuf,
    cfg: AppConfig,
    views: HashMap<String, JobView>,
    page: Page,
    /// The job the job page and its actions refer to.
    selected: Option<String>,
    watchdog: Watchdog,
    followups: FollowUpQueue,
    watchers: HashMap<String, JobWatcher>,
    watch_problems: HashMap<String, String>,
    tray: Option<TrayHandle>,
    tray_error: Option<String>,
    /// The app is registered on the session bus, so launching it again presents this
    /// window. Checked before the window may hide without a tray.
    relaunch_ok: bool,
    poll_in_flight: bool,
    last_poll: Option<Instant>,
    force_poll: bool,
    systemd_error: Option<String>,
    startup_problem: Option<String>,
    rclone_version: Option<String>,
    list_dirty: bool,
    activity_key: String,
    /// Activity scoped to one job (from its page), or every job.
    activity_filter: Option<String>,
    has_remotes: Option<bool>,
    tray_notice_dismissed: bool,
    hide_on_close: Rc<Cell<bool>>,
    previews: PreviewManager,
    /// Review windows by job; hidden, never destroyed, while the app runs.
    review_windows: HashMap<String, ReviewWindow>,
    /// Jobs whose units are being removed.
    deleting: Vec<String>,
    /// The job whose Choose folders page is open (shown in place of its job page).
    choosing: Option<String>,
    /// Background inventories by job.
    loaders: HashMap<String, InventoryLoader>,
    inventory_generation: u64,
    /// Jobs whose folders were chosen in this session (their review is the preview).
    chosen: Vec<String>,
    /// The ticked selection behind each chosen job's preview, to check the finished
    /// plan against. Only kept when no advanced pattern rules apply.
    chosen_selection: HashMap<String, (Selection, String)>,
    _ui_lock: Option<FileLock>,
}

pub struct AppWidgets {
    toasts: adw::ToastOverlay,
    leaflet: adw::Leaflet,
    sidebar_box: gtk::Box,
    content_box: gtk::Box,
    content_title: adw::WindowTitle,
    back_btn: gtk::Button,
    nav_top: gtk::ListBox,
    nav_activity: gtk::ListBox,
    job_list: gtk::ListBox,
    job_rows: HashMap<String, StatusRow>,
    stack: gtk::Stack,
    empty: adw::StatusPage,
    empty_btn: gtk::Button,
    sys_banner: gtk::Box,
    sys_banner_text: gtk::Label,
    tray_bar: gtk::Box,
    strip: TaskStrip,
    ov: OverviewPage,
    act: ActivityPage,
    d: Dashboard,
    choose: ChoosePage,
}

struct OverviewPage {
    icon: gtk::Image,
    headline: gtk::Label,
    subline: gtk::Label,
    banner: Banner,
    list: gtk::ListBox,
    rows: HashMap<String, StatusRow>,
    extras: HashMap<String, RowExtras>,
    recent: gtk::ListBox,
    recent_key: String,
}

/// The inline action and the menu at the end of an overview row.
struct RowExtras {
    menu: JobMenu,
    action: gtk::Button,
}

struct ActivityPage {
    title: gtk::Label,
    stack: gtk::Stack,
    list: gtk::ListBox,
}

/// Background work outside the scrolling content. Hidden when empty.
struct TaskStrip {
    bar: gtk::Box,
    ids: Vec<String>,
    labels: Vec<gtk::Label>,
    main: Option<gtk::Label>,
}

struct Dashboard {
    title: gtk::Label,
    paths: gtk::Label,
    sync_btn: gtk::Button,
    sync_reason: gtk::Label,
    menu: JobMenu,
    banner: Banner,
    status_icon: gtk::Image,
    card_actions: gtk::Box,
    card_action: gtk::Button,
    headline: gtk::Label,
    detail: gtk::Label,
    progress: gtk::ProgressBar,
    f_last: gtk::Label,
    f_next: gtk::Label,
    f_watch: gtk::Label,
    active_grid: gtk::Grid,
    f_bytes: gtk::Label,
    f_speed: gtk::Label,
    f_eta: gtk::Label,
    transfers_box: gtk::Box,
    transfers: gtk::ListBox,
    transfer_rows: Vec<TransferRow>,
    recent_box: gtk::Box,
    recent: gtk::ListBox,
    recent_key: String,
    history: gtk::ListBox,
    history_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BannerKind {
    Warning,
    Error,
}

struct BannerSpec {
    kind: BannerKind,
    title: String,
    text: String,
    action: Option<String>,
}

/// One banner with the job it is about, its one resolving action and View Log.
struct Banner {
    bx: gtk::Box,
    icon: gtk::Image,
    title: gtk::Label,
    text: gtk::Label,
    action: gtk::Button,
    id: Rc<RefCell<String>>,
}

impl Banner {
    fn new(tx: &relm4::Sender<AppMsg>) -> Self {
        Self::build(tx, false)
    }

    /// About two lines: the title and one sentence, with the buttons beside them.
    fn compact(tx: &relm4::Sender<AppMsg>) -> Self {
        Self::build(tx, true)
    }

    fn build(tx: &relm4::Sender<AppMsg>, compact: bool) -> Self {
        let id = Rc::new(RefCell::new(String::new()));
        let icon = gtk::Image::builder().valign(gtk::Align::Start).build();
        let title = ui::heading("");
        title.set_wrap(true);
        let text = ui::label("");
        let action = gtk::Button::new();
        action.add_css_class("pill");
        {
            let (tx, id) = (tx.clone(), id.clone());
            action.connect_clicked(move |_| tx.emit(AppMsg::AlertAction(id.borrow().clone())));
        }
        let log = gtk::Button::with_label("View Log");
        log.add_css_class("flat");
        {
            let (tx, id) = (tx.clone(), id.clone());
            log.connect_clicked(move |_| tx.emit(AppMsg::ViewLogFor(id.borrow().clone())));
        }
        let buttons = gtk::Box::builder().spacing(8).build();
        buttons.add_css_class("banner-actions");
        buttons.append(&action);
        buttons.append(&log);
        let body = gtk::Box::new(gtk::Orientation::Vertical, if compact { 2 } else { 4 });
        body.set_hexpand(true);
        body.append(&title);
        body.append(&text);
        let bx = gtk::Box::builder().spacing(12).visible(false).build();
        bx.add_css_class("alert-box");
        bx.append(&icon);
        bx.append(&body);
        if compact {
            bx.add_css_class("compact");
            icon.set_valign(gtk::Align::Center);
            buttons.set_valign(gtk::Align::Center);
            bx.append(&buttons);
        } else {
            body.append(&buttons);
        }
        Banner {
            bx,
            icon,
            title,
            text,
            action,
            id,
        }
    }

    fn show(&self, id: &str, spec: Option<BannerSpec>) {
        let Some(s) = spec else {
            self.bx.set_visible(false);
            return;
        };
        *self.id.borrow_mut() = id.to_string();
        self.bx.set_visible(true);
        self.title.set_label(&s.title);
        self.text.set_label(&s.text);
        self.text.set_visible(!s.text.is_empty());
        self.action.set_visible(s.action.is_some());
        if let Some(a) = &s.action {
            self.action.set_label(a);
        }
        let (icon, class) = match s.kind {
            BannerKind::Warning => ("dialog-warning-symbolic", "warning"),
            BannerKind::Error => ("dialog-error-symbolic", "error"),
        };
        self.icon.set_icon_name(Some(icon));
        for c in ["info", "warning", "error"] {
            self.bx.remove_css_class(c);
        }
        self.bx.add_css_class(class);
        // Only a pending review is a suggested step; cancelling never is, and a red
        // suggested button on a red banner would read as destructive.
        if s.kind == BannerKind::Warning {
            self.action.add_css_class("suggested-action");
        } else {
            self.action.remove_css_class("suggested-action");
        }
        self.bx
            .update_property(&[gtk::accessible::Property::Description(&s.title)]);
    }
}

type JobFn = fn(String) -> AppMsg;

/// Job actions shared by the job header menu and every overview row menu.
fn job_actions() -> Vec<(&'static str, JobFn)> {
    fn on(id: String, msg: AppMsg) -> AppMsg {
        AppMsg::ForJob(id, Box::new(msg))
    }
    vec![
        ("sync", |id| on(id, AppMsg::SyncNow)),
        ("preview", |id| on(id, AppMsg::DryRun)),
        ("cancel-preview", AppMsg::CancelPreview),
        ("pause", |id| on(id, AppMsg::TogglePause)),
        ("resume", |id| on(id, AppMsg::TogglePause)),
        ("stop", |id| on(id, AppMsg::StopRun)),
        ("open-folder", |id| on(id, AppMsg::OpenLocal)),
        ("open-drive", |id| on(id, AppMsg::OpenRemote)),
        ("exclusions", |id| on(id, AppMsg::EditFilters)),
        ("edit", |id| on(id, AppMsg::EditJob)),
        ("view-log", AppMsg::ViewLogFor),
        ("delete", |id| on(id, AppMsg::DeleteJob)),
    ]
}

/// The menu, in the spec's order: run actions, open actions, settings, then Delete
/// alone after a separator. Actions that do not apply are hidden, not greyed out.
fn job_menu_model(with_sync: bool) -> gtk::gio::Menu {
    let item = |label: &str, action: &str, hide: bool| {
        let i = gtk::gio::MenuItem::new(Some(label), Some(action));
        if hide {
            i.set_attribute_value("hidden-when", Some(&"action-disabled".to_variant()));
        }
        i
    };
    let menu = gtk::gio::Menu::new();
    let run = gtk::gio::Menu::new();
    if with_sync {
        run.append_item(&item("Sync Now", "job.sync", false));
    }
    run.append_item(&item("Preview Changes", "job.preview", true));
    run.append_item(&item("Cancel Preview", "job.cancel-preview", true));
    run.append_item(&item("Pause", "job.pause", true));
    run.append_item(&item("Resume", "job.resume", true));
    run.append_item(&item("Stop", "job.stop", true));
    menu.append_section(None, &run);
    let open = gtk::gio::Menu::new();
    open.append_item(&item("Open Folder", "job.open-folder", false));
    open.append_item(&item("Open in Drive", "job.open-drive", false));
    menu.append_section(None, &open);
    let settings = gtk::gio::Menu::new();
    settings.append_item(&item("Exclusions\u{2026}", "job.exclusions", false));
    settings.append_item(&item("Edit Job\u{2026}", "job.edit", false));
    settings.append_item(&item("View Log", "job.view-log", false));
    menu.append_section(None, &settings);
    let danger = gtk::gio::Menu::new();
    danger.append_item(&item("Delete\u{2026}", "job.delete", false));
    menu.append_section(None, &danger);
    menu
}

struct JobMenu {
    group: gtk::gio::SimpleActionGroup,
    actions: Vec<(&'static str, gtk::gio::SimpleAction)>,
    id: Rc<RefCell<String>>,
}

impl JobMenu {
    fn new(tx: &relm4::Sender<AppMsg>, id: &str) -> Self {
        let group = gtk::gio::SimpleActionGroup::new();
        let id = Rc::new(RefCell::new(id.to_string()));
        let mut actions = Vec::new();
        for (name, f) in job_actions() {
            let a = gtk::gio::SimpleAction::new(name, None);
            let (tx, id) = (tx.clone(), id.clone());
            a.connect_activate(move |_, _| tx.emit(f(id.borrow().clone())));
            group.add_action(&a);
            actions.push((name, a));
        }
        JobMenu { group, actions, id }
    }

    fn apply(&self, g: &JobGates) {
        for (name, a) in &self.actions {
            a.set_enabled(match *name {
                "sync" => g.sync_now.is_ok(),
                "preview" => g.preview,
                "cancel-preview" => g.cancel_preview,
                "pause" => g.pause,
                "resume" => g.resume,
                "stop" => g.stop,
                _ => true,
            });
        }
    }

    fn button(&self, with_sync: bool, tooltip: &str) -> gtk::MenuButton {
        let mb = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .menu_model(&job_menu_model(with_sync))
            .tooltip_text(tooltip)
            .valign(gtk::Align::Center)
            .build();
        mb.update_property(&[gtk::accessible::Property::Label(tooltip)]);
        mb.insert_action_group("job", Some(&self.group));
        mb
    }
}

/// A live transfer row, updated in place while the same files are moving.
struct TransferRow {
    name: String,
    row: gtk::Box,
    icon: gtk::Image,
    bar: gtk::ProgressBar,
    info: gtk::Label,
}

impl TransferRow {
    fn new(name: &str) -> Self {
        let icon = gtk::Image::new();
        let label = gtk::Label::builder()
            .label(name)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let bar = gtk::ProgressBar::builder()
            .valign(gtk::Align::Center)
            .width_request(120)
            .build();
        let info = gtk::Label::builder().xalign(1.0).width_chars(22).build();
        info.add_css_class("dim-label");
        info.add_css_class("numeric");
        info.add_css_class("caption");
        let row = gtk::Box::builder()
            .spacing(12)
            .margin_start(12)
            .margin_end(12)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        row.append(&icon);
        row.append(&label);
        row.append(&bar);
        row.append(&info);
        TransferRow {
            name: name.to_string(),
            row,
            icon,
            bar,
            info,
        }
    }

    fn update(&self, t: &Transferring) {
        let dir = t.direction();
        self.icon.set_icon_name(Some(dir.icon_name()));
        self.icon.set_tooltip_text(Some(dir.label()));
        for c in ["direction-up", "direction-down"] {
            self.icon.remove_css_class(c);
        }
        match dir {
            Direction::Upload => self.icon.add_css_class("direction-up"),
            Direction::Download => self.icon.add_css_class("direction-down"),
            Direction::Unknown => {}
        }
        self.bar
            .set_fraction((t.percentage as f64 / 100.0).clamp(0.0, 1.0));
        let eta = t
            .eta
            .map(|e| format!(" \u{b7} {} left", human_duration(e)))
            .unwrap_or_default();
        self.info.set_label(&format!(
            "{}% \u{b7} {}/s{eta}",
            t.percentage,
            human_bytes(t.speed)
        ));
        self.row
            .update_property(&[gtk::accessible::Property::Description(&format!(
                "{} {}, {}%",
                dir.label(),
                self.name,
                t.percentage
            ))]);
    }
}

/// One plain sentence for a failed job; rclone's own wording stays in View Log.
fn failure_sentence(view: Option<&JobView>) -> String {
    match view.map(|v| v.status) {
        Some(JobStatus::Offline) => {
            "Check the internet connection. It tries again on the next scheduled run.".into()
        }
        Some(JobStatus::Retrying) => "It tries again shortly.".into(),
        _ => "The last sync failed. View Log has the details.".into(),
    }
}

/// The overview banner's one short sentence about what happens next.
fn retry_sentence(view: Option<&JobView>, paused: bool) -> String {
    match view {
        _ if paused => "Paused. Resume it to try again.".into(),
        Some(v) if v.status == JobStatus::Retrying => "Will retry automatically.".into(),
        Some(v) if v.timer_enabled => "Will retry automatically.".into(),
        _ => "Retry when you are ready.".into(),
    }
}

/// When the next scheduled run is: a missing schedule and an unknown time differ.
fn next_run_text(view: Option<&JobView>, paused: bool, running: bool, blocked: bool) -> String {
    let Some(v) = view else {
        return "Checking\u{2026}".into();
    };
    if running {
        "Running now".into()
    } else if paused {
        "Paused".into()
    } else if blocked {
        "After you review the changes".into()
    } else {
        match v.next_run {
            Some(t) => format_time(Some(t)),
            None if !v.timer_enabled => "No schedule (timer is off)".into(),
            None => "Not known right now".into(),
        }
    }
}

fn history_row(title: &str, r: &RunRecord) -> adw::ActionRow {
    let (icon, sub) = history_line(r);
    let row = adw::ActionRow::builder()
        .title(gtk::glib::markup_escape_text(title).as_str())
        .subtitle(gtk::glib::markup_escape_text(&sub).as_str())
        .subtitle_lines(3)
        .build();
    let img = gtk::Image::from_icon_name(icon);
    if r.outcome == Outcome::Failed {
        img.add_css_class("state-error");
    }
    row.add_prefix(&img);
    row
}

/// Plain wording for a run in the history (no internal terms like "lock" or origin).
pub fn history_line(r: &RunRecord) -> (&'static str, String) {
    let (icon, word) = match r.outcome {
        Outcome::Success => ("object-select-symbolic", "Finished"),
        Outcome::Failed => ("dialog-error-symbolic", "Failed"),
        Outcome::Skipped => (
            "media-skip-forward-symbolic",
            "Skipped, another sync was already running",
        ),
        Outcome::Cancelled => ("process-stop-symbolic", "Stopped"),
    };
    let mut sub = format!("{} \u{2022} {word}", r.finished.format("%a %b %e %H:%M"));
    if r.copies + r.deletes > 0 {
        sub.push_str(&format!(
            " \u{2022} {} copied, {} deleted",
            r.copies, r.deletes
        ));
    }
    if let Some(i) = &r.issue {
        sub.push_str(&format!("\n{}", i.title()));
    }
    (icon, sub)
}

fn toast(widgets: &AppWidgets, text: &str) {
    let t = adw::Toast::new(gtk::glib::markup_escape_text(text).as_str());
    widgets.toasts.add_toast(t);
}

/// An error that needs no decision: a toast with the first line, details on stderr.
fn error_toast(widgets: &AppWidgets, heading: &str, body: &str) {
    eprintln!("{heading}: {body}");
    let first = body.lines().next().unwrap_or_default();
    let text = if first.is_empty() {
        heading.to_string()
    } else {
        format!("{heading}: {first}")
    };
    toast(widgets, &text);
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

    fn state_of(&self, id: &str) -> DisplayState {
        display_state(self.views.get(id), self.previews.is_previewing(id))
    }

    /// Short text under a job's name.
    fn state_text(&self, id: &str) -> String {
        let state = self.state_of(id);
        match state {
            DisplayState::Previewing => self
                .previews
                .get(id)
                .map(|t| match t.state {
                    TaskState::WaitingForLock { .. } => "Preview waiting\u{2026}".to_string(),
                    _ => state.label().to_string(),
                })
                .unwrap_or_else(|| state.label().into()),
            DisplayState::Syncing => match self.views.get(id).and_then(|v| v.stats.as_ref()) {
                Some(s) if s.total_bytes > 0 => format!(
                    "Syncing \u{b7} {}%",
                    (s.bytes as f64 * 100.0 / s.total_bytes as f64).round() as u32
                ),
                _ => state.label().into(),
            },
            DisplayState::Error => match self.views.get(id).map(|v| v.status) {
                Some(JobStatus::Offline) => "Couldn't reach Google Drive".into(),
                Some(JobStatus::AuthExpired) => "Account needs reconnecting".into(),
                Some(JobStatus::Retrying) => "Error, retrying soon".into(),
                _ => state.label().into(),
            },
            _ => state.label().into(),
        }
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

    /// Run a systemctl action on a worker thread; the result comes back as UnitsDone.
    fn units_task(
        &self,
        sender: &ComponentSender<Self>,
        heading: &str,
        ok_toast: Option<String>,
        work: impl FnOnce(&UnitManager) -> anyhow::Result<()> + Send + 'static,
    ) {
        let (paths, exe, heading) = (self.paths.clone(), self.exe.clone(), heading.to_string());
        sender.spawn_oneshot_command(move || {
            let units = UnitManager {
                paths: &paths,
                exe: &exe,
            };
            CmdMsg::UnitsDone(
                work(&units)
                    .map(|_| ok_toast)
                    .map_err(|e| (heading, format!("{e:#}"))),
            )
        });
    }

    /// Start a normal sync in the background, after the same gates as before.
    fn start_sync(
        &mut self,
        id: &str,
        sender: &ComponentSender<Self>,
        ok_toast: Option<String>,
    ) -> Result<(), String> {
        self.may_sync(id)?;
        let id = id.to_string();
        self.units_task(sender, "Could not start the sync", ok_toast, move |u| {
            u.start_sync(&id)
        });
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
                if message.starts_with(BlockReason::UploadLimit.title()) {
                    format!("Paused until tomorrow: {}", self.label_of(&job_id))
                } else {
                    format!("Sync stopped: {}", self.label_of(&job_id))
                },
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

    /// Pause state is a marker file (instant); the timer change runs in the background.
    fn set_paused(
        &mut self,
        id: &str,
        paused: bool,
        sender: &ComponentSender<Self>,
        ok_toast: Option<String>,
    ) -> Result<(), String> {
        let job = self.cfg.job(id).cloned().ok_or("no such job")?;
        self.store()
            .set_paused(id, paused)
            .map_err(|e| format!("{e:#}"))?;
        self.units_task(sender, "Could not change the timer", ok_toast, move |u| {
            u.apply_timer_state(&job, paused)
        });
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
                .block(&id, BlockReason::NeedsBaseline, "This folder is new.")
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
                        "The local or remote folder changed.",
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
                needs_review,
                result,
            }
        });
        Ok(())
    }

    /// Start a preview of a job in the background. With open (the user asked for it)
    /// show its window; automatic previews (new job, changed exclusions) never open one.
    fn start_preview(
        &mut self,
        id: &str,
        kind: RunKind,
        open: bool,
        sender: &ComponentSender<Self>,
        widgets: &AppWidgets,
        parent: &gtk::Window,
    ) {
        let Some(job) = self.cfg.job(id).cloned() else {
            return;
        };
        let wait = self.running(id);
        let notice = self.previews.start(
            &self.cfg,
            &self.paths,
            &job,
            kind,
            wait,
            sender.input_sender(),
        );
        self.handle_notice(notice, sender, widgets);
        if open {
            self.open_review(id, parent, sender);
        }
        self.refresh_review(id);
    }

    /// A new job (or one with new paths) whose folders have not been chosen yet in
    /// this session and has no preview: its review starts with Choose folders.
    fn wants_choose(&self, id: &str) -> bool {
        self.previews.get(id).is_none()
            && !self.chosen.iter().any(|c| c == id)
            && self
                .store()
                .blocked(id)
                .is_some_and(|b| b.reason == BlockReason::NeedsBaseline)
            && !self.store().load(id).baseline_established
    }

    /// Prepare preview: save the selection as the job's rules (the existing filter
    /// path, which forces the reviewed re-baseline) and start the filtered dry run in
    /// the background. Nothing syncs until the user confirms the review.
    fn confirm_choice(
        &mut self,
        id: &str,
        replace_ok: bool,
        sender: &ComponentSender<Self>,
        widgets: &mut AppWidgets,
        window: &gtk::Window,
    ) {
        let Some((mode, rules, bad, ready, picked, exact)) = widgets.choose.with(id, |d| {
            let picked = d
                .kept
                .is_empty()
                .then(|| (d.sel.clone(), d.check_filename.clone()));
            (
                d.mode,
                d.rules(),
                d.verify(),
                d.folders_ready(),
                picked,
                d.exact,
            )
        }) else {
            return;
        };
        if !ready {
            toast(widgets, "Wait for the folder list to load first.");
            return;
        }
        if !bad.is_empty() {
            error_toast(
                widgets,
                "These choices could not be turned into rules",
                &format!(
                    "The rules would not match the tree for {}. Nothing was saved.",
                    bad.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
                ),
            );
            return;
        }
        if !exact && !replace_ok {
            let tx = sender.input_sender().clone();
            let id = id.to_string();
            ui::confirm(
                window,
                "Replace the existing rules?",
                "Some of this folder\u{2019}s rules can\u{2019}t be shown as checkboxes. Saving rewrites them from the tree, so they may not work exactly as they did. Pattern rules are kept. To keep every rule as written, cancel and use Advanced Rules.",
                "Replace Rules",
                true,
                move || tx.emit(AppMsg::ChooseConfirmReplacing(id.clone())),
            );
            return;
        }
        let changed = match self.on_filters_saved(id, mode, rules, sender) {
            Ok(c) => c,
            Err(e) => {
                error_toast(widgets, "Could not save what syncs", &e);
                return;
            }
        };
        if !self.chosen.iter().any(|c| c == id) {
            self.chosen.push(id.to_string());
        }
        match picked {
            Some(p) => {
                self.chosen_selection.insert(id.to_string(), p);
            }
            None => {
                self.chosen_selection.remove(id);
            }
        }
        self.choosing = None;
        self.loaders.remove(id);
        match self.store().blocked(id) {
            Some(_) if !changed && (self.preview_ready(id) || self.previews.is_previewing(id)) => {
                toast(
                    widgets,
                    "Nothing changed. The preview for this choice is still current.",
                );
            }
            Some(b) => {
                let kind = b.reason.recovery_kind();
                self.start_preview(id, kind, false, sender, widgets, window);
                toast(
                    widgets,
                    "Preparing a preview of what will sync. You can keep using the app.",
                );
            }
            None if changed => toast(widgets, "Saved"),
            None => toast(widgets, "Nothing changed"),
        }
        self.refresh_review(id);
    }

    /// Planned paths the user left unchecked in Choose folders, if the finished
    /// preview has any. None when it matches (or there is nothing to compare).
    fn plan_outside_choice(&self, id: &str) -> Option<Vec<String>> {
        let (sel, check) = self.chosen_selection.get(id)?;
        let task = self.previews.get(id)?;
        let TaskState::Ready(result) = &task.state else {
            return None;
        };
        let off = outside_selection(sel, check, result.changes.iter().map(|c| c.path.as_str()));
        if off.is_empty() {
            None
        } else {
            eprintln!("preview for {id} plans {} unchecked path(s)", off.len());
            Some(off)
        }
    }

    /// A finished preview that still matches the job's inputs and can be reviewed.
    fn preview_ready(&self, id: &str) -> bool {
        self.previews.get(id).is_some_and(|t| {
            !t.is_active()
                && matches!(t.state, TaskState::Ready(_))
                && self.cfg.job(id).map(input_revision) == Some(t.revision)
        })
    }

    fn open_review(&mut self, id: &str, parent: &gtk::Window, sender: &ComponentSender<Self>) {
        if !self.review_windows.contains_key(id) {
            let w = ReviewWindow::new(parent, id, sender.input_sender().clone());
            self.review_windows.insert(id.to_string(), w);
        }
        self.refresh_review(id);
        if let Some(w) = self.review_windows.get(id) {
            w.win.present();
        }
    }

    fn refresh_review(&self, id: &str) {
        let Some(w) = self.review_windows.get(id) else {
            return;
        };
        let job = self.cfg.job(id);
        let label = job
            .map(|j| j.display_label().to_string())
            .unwrap_or_default();
        let task = self.previews.get(id);
        let stale = match (task, job) {
            (Some(t), Some(j)) => t.revision != input_revision(j),
            _ => false,
        };
        let first = !self.store().load(id).baseline_established;
        w.update(&label, task, stale, first);
    }

    fn handle_notice(
        &self,
        notice: Option<Notice>,
        sender: &ComponentSender<Self>,
        widgets: &AppWidgets,
    ) {
        match notice {
            None => {}
            Some(Notice::RetryAfter(id, generation, delay)) => {
                let tx = sender.input_sender().clone();
                gtk::glib::timeout_add_local_once(delay, move || {
                    tx.emit(AppMsg::PreviewRetry(id, generation));
                });
            }
            Some(Notice::Ready(id)) => {
                let label = self.label_of(&id);
                if let Some(off) = self.plan_outside_choice(&id) {
                    error_toast(
                        widgets,
                        &format!("{label}: the preview does not match your choice"),
                        &format!(
                            "It would sync {} item(s) you left unchecked, such as {}. Nothing has changed and this folder stays paused for review. Check Advanced Rules before you confirm.",
                            off.len(),
                            off.first().cloned().unwrap_or_default()
                        ),
                    );
                    return;
                }
                let t = adw::Toast::builder()
                    .title(
                        gtk::glib::markup_escape_text(&format!("Preview ready: {label}")).as_str(),
                    )
                    .button_label("Review")
                    .action_name("win.open-preview")
                    .action_target(&id.to_variant())
                    .timeout(8)
                    .build();
                widgets.toasts.add_toast(t);
                if !self.window_visible(widgets) {
                    notify::send(
                        &format!("Preview ready: {label}"),
                        "Open GDrive RS to review it. Nothing changes until you confirm.",
                        false,
                    );
                }
            }
            Some(Notice::Failed(id, message)) => {
                let label = self.label_of(&id);
                let t = adw::Toast::builder()
                    .title(gtk::glib::markup_escape_text(&format!("{label}: {message}")).as_str())
                    .button_label("Details")
                    .action_name("win.open-preview")
                    .action_target(&id.to_variant())
                    .build();
                widgets.toasts.add_toast(t);
            }
        }
    }

    fn window_visible(&self, widgets: &AppWidgets) -> bool {
        widgets
            .toasts
            .root()
            .and_downcast::<gtk::Window>()
            .is_some_and(|w| w.is_visible())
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
        // Writes the filter file and unit files only; no systemctl call.
        self.units()
            .write_job_files(&self.cfg, &job)
            .map_err(|e| format!("{e:#}"))?;
        let store = self.store();
        if store.load(id).baseline_established {
            store
                .block(id, BlockReason::FiltersChanged, "What syncs changed.")
                .map_err(|e| format!("{e:#}"))?;
        }
        self.restart_watcher(id, sender);
        self.force_poll = true;
        Ok(true)
    }

    /// Forget a job locally once its units and state are gone.
    fn forget_job(&mut self, id: &str) {
        self.cfg.jobs.retain(|j| j.id != id);
        self.watchers.remove(id);
        self.views.remove(id);
        self.watchdog.forget(id);
        self.followups.forget(id);
        self.previews.cancel(id);
        if let Some(w) = self.review_windows.remove(id) {
            w.win.destroy();
        }
        if self.selected.as_deref() == Some(id) {
            self.selected = None;
            self.page = Page::Overview;
        }
        self.list_dirty = true;
    }

    fn update_inner(
        &mut self,
        msg: AppMsg,
        sender: &ComponentSender<Self>,
        widgets: &mut AppWidgets,
        root: &adw::ApplicationWindow,
    ) {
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
                // Waiting previews count down in their windows.
                let waiting: Vec<String> = self
                    .previews
                    .active()
                    .iter()
                    .filter(|t| matches!(t.state, TaskState::WaitingForLock { .. }))
                    .map(|t| t.job_id.clone())
                    .collect();
                for id in waiting {
                    self.refresh_review(&id);
                }
            }
            AppMsg::Navigate(page) => {
                if let Page::Job(id) = &page {
                    if self.cfg.job(id).is_none() {
                        return;
                    }
                    self.selected = Some(id.clone());
                }
                if page == Page::Activity {
                    self.activity_filter = None;
                    self.activity_key.clear();
                }
                if self.page != page {
                    self.page = page;
                }
                // Leaving keeps the draft; Exclusions or the banner reopen it.
                self.choosing = None;
                if widgets.leaflet.is_folded() {
                    widgets.leaflet.set_visible_child(&widgets.content_box);
                }
            }
            AppMsg::NavigateBack => {
                widgets.leaflet.set_visible_child(&widgets.sidebar_box);
            }
            AppMsg::NewJob => {
                dialogs::job_editor::open(window, &self.cfg, None, sender.input_sender().clone())
            }
            AppMsg::EditJob => {
                if let Some(job) = self.selected_job().cloned() {
                    dialogs::job_editor::open(
                        window,
                        &self.cfg,
                        Some(job),
                        sender.input_sender().clone(),
                    );
                }
            }
            AppMsg::JobSaved(job, is_new) => {
                let id = job.id.clone();
                match self.on_job_saved(*job, is_new, sender) {
                    Ok(()) => {
                        self.page = Page::Job(id.clone());
                        // A preview computed for the old paths or rules is now stale;
                        // the review window says so and offers a fresh one.
                        self.refresh_review(&id);
                        toast(
                            widgets,
                            if is_new {
                                "Setting up the new folder\u{2026}"
                            } else {
                                "Saving the job\u{2026}"
                            },
                        );
                    }
                    Err(e) => error_toast(widgets, "Could not save the job", &e),
                }
            }
            AppMsg::DeleteJob => {
                if let Some(job) = self.selected_job() {
                    let tx = sender.input_sender().clone();
                    let id = job.id.clone();
                    let preview_note = if self.previews.is_previewing(&id) {
                        " Its running preview is cancelled."
                    } else {
                        ""
                    };
                    ui::confirm(
                        window,
                        &format!("Delete \u{201c}{}\u{201d}?", job.display_label()),
                        &format!(
                            "Its schedule, service and exclusion rules are removed and it stops syncing.{preview_note} No files are deleted: {} and the Google Drive folder {} stay as they are.",
                            job.local_path.display(),
                            job.remote_spec()
                        ),
                        "Delete",
                        true,
                        move || tx.emit(AppMsg::DeleteConfirmed(id.clone())),
                    );
                }
            }
            AppMsg::DeleteConfirmed(id) => {
                if self.deleting.contains(&id) {
                    return;
                }
                self.deleting.push(id.clone());
                self.previews.cancel(&id);
                let (paths, exe) = (self.paths.clone(), self.exe.clone());
                sender.spawn_oneshot_command(move || {
                    let units = UnitManager {
                        paths: &paths,
                        exe: &exe,
                    };
                    let result = units
                        .remove_job(&id)
                        .and_then(|_| StateStore::new(&paths).purge(&id))
                        .map_err(|e| format!("{e:#}"));
                    CmdMsg::JobRemoved(id, result)
                });
            }
            AppMsg::EditFilters => {
                // The same tree as the first sync is the Exclusions editor.
                if let Some(id) = self.selected.clone() {
                    sender.input(AppMsg::OpenChoose(id, false));
                }
            }
            AppMsg::OpenChoose(id, first) => {
                let Some(job) = self.cfg.job(&id).cloned() else {
                    return;
                };
                self.inventory_generation += 1;
                let generation = self.inventory_generation;
                widgets.choose.open(&job, first, generation);
                // Cached drafts show at once; a fresh listing refreshes them.
                self.loaders.insert(
                    id.clone(),
                    InventoryLoader::start(
                        &self.cfg,
                        &job,
                        generation,
                        sender.input_sender().clone(),
                    ),
                );
                self.selected = Some(id.clone());
                self.page = Page::Job(id.clone());
                self.choosing = Some(id);
                if widgets.leaflet.is_folded() {
                    widgets.leaflet.set_visible_child(&widgets.content_box);
                }
                widgets.choose.focus();
            }
            AppMsg::Inventory(id, generation, ev) => {
                widgets.choose.apply(&id, generation, ev);
            }
            AppMsg::ChooseRefresh(id) => {
                let first = widgets.choose.is_first(&id);
                widgets.choose.discard(&id);
                sender.input(AppMsg::OpenChoose(id, first));
            }
            AppMsg::ChooseAdvanced(id) => {
                if let Some(job) = self.cfg.job(&id).cloned() {
                    dialogs::filters::open(window, &self.cfg, job, sender.input_sender().clone());
                }
            }
            AppMsg::ChooseBack(id) => {
                let first = widgets.choose.is_first(&id);
                self.choosing = None;
                self.loaders.remove(&id);
                if first {
                    // Step 1 again, with the draft kept for when the user returns.
                    sender.input(AppMsg::ForJob(id, Box::new(AppMsg::EditJob)));
                }
            }
            AppMsg::ChooseConfirm(id) => self.confirm_choice(&id, false, sender, widgets, window),
            AppMsg::ChooseConfirmReplacing(id) => {
                self.confirm_choice(&id, true, sender, widgets, window)
            }
            AppMsg::FiltersSaved(id, mode, rules) => {
                widgets.choose.discard(&id);
                self.chosen_selection.remove(&id);
                if self.choosing.as_deref() == Some(id.as_str()) {
                    self.choosing = None;
                }
                match self.on_filters_saved(&id, mode, rules, sender) {
                    Ok(true) => {
                        if let Some(b) = self.store().blocked(&id) {
                            // A reviewed re-baseline is required: prepare its preview
                            // in the background. The job shows "Previewing", then
                            // "Review needed"; no window opens on its own.
                            let kind = b.reason.recovery_kind();
                            self.start_preview(&id, kind, false, sender, widgets, window);
                            toast(widgets, "Exclusions saved. Preparing a preview\u{2026}");
                        } else {
                            self.refresh_review(&id);
                            toast(widgets, "Exclusions saved");
                        }
                    }
                    Ok(false) => {}
                    Err(e) => error_toast(widgets, "Could not save exclusions", &e),
                }
            }
            AppMsg::SyncNow => {
                if let Some(id) = self.selected.clone() {
                    if self.previews.is_previewing(&id) {
                        toast(
                            widgets,
                            "A preview of this folder is running. Sync when it finishes.",
                        );
                    } else if let Err(e) = self.start_sync(&id, sender, Some("Sync started".into()))
                    {
                        toast(widgets, &e);
                    }
                }
            }
            AppMsg::DryRun => {
                if let Some(id) = self.selected.clone() {
                    sender.input(AppMsg::StartReview(id, RunKind::DryRun));
                }
            }
            AppMsg::StartReview(id, kind) => {
                // A running preview (of any kind) is shown, never restarted; a
                // finished one is reused only while it is still current.
                let reusable = self.previews.get(&id).is_some_and(|t| {
                    t.is_active()
                        || (t.kind == kind
                            && matches!(t.state, TaskState::Ready(_))
                            && self.cfg.job(&id).map(input_revision) == Some(t.revision))
                });
                if reusable {
                    self.open_review(&id, window, sender);
                } else {
                    self.start_preview(&id, kind, true, sender, widgets, window);
                }
            }
            AppMsg::OpenPreview(id) => self.open_review(&id, window, sender),
            AppMsg::RerunPreview(id) => {
                let kind = self
                    .previews
                    .get(&id)
                    .map(|t| t.kind)
                    .or_else(|| self.store().blocked(&id).map(|b| b.reason.recovery_kind()))
                    .unwrap_or(RunKind::DryRun);
                self.start_preview(&id, kind, true, sender, widgets, window);
            }
            AppMsg::CancelPreview(id) => {
                if self.previews.cancel(&id) {
                    toast(widgets, "Preview cancelled");
                }
                self.refresh_review(&id);
                if let Some(w) = self.review_windows.get(&id) {
                    w.win.set_visible(false);
                }
            }
            AppMsg::Preview(ev) => {
                let id = ev.job_id.clone();
                let notice = self.previews.on_event(ev);
                self.handle_notice(notice, sender, widgets);
                self.refresh_review(&id);
            }
            AppMsg::PreviewRetry(id, generation) => {
                if let Some(job) = self.cfg.job(&id).cloned() {
                    let still = self.running(&id);
                    let notice = self.previews.retry(
                        &self.cfg,
                        &self.paths,
                        &job,
                        generation,
                        still,
                        sender.input_sender(),
                    );
                    self.handle_notice(notice, sender, widgets);
                    self.refresh_review(&id);
                }
            }
            AppMsg::ReviewConfirmed(id, generation) => {
                let Some(job) = self.cfg.job(&id).cloned() else {
                    return;
                };
                let Some(task) = self.previews.get(&id) else {
                    return;
                };
                // Only the reviewed, current result may run: never a stale, older or
                // unfinished one.
                if task.generation != generation || !task.confirmable(Some(input_revision(&job))) {
                    toast(
                        widgets,
                        "This preview is out of date. Run a fresh preview first.",
                    );
                    self.refresh_review(&id);
                    return;
                }
                let kind = task.kind.real_counterpart();
                if let Some(w) = self.review_windows.get(&id) {
                    w.win.set_visible(false);
                }
                let started = format!(
                    "{} started. It keeps running if you close the window.",
                    kind.label()
                );
                let result = match kind {
                    RunKind::Sync => self.start_sync(&id, sender, Some(started)),
                    RunKind::Resync | RunKind::Force => {
                        self.units_task(
                            sender,
                            "Could not start the run",
                            Some(started),
                            move |u| u.start_transient(&job, kind),
                        );
                        Ok(())
                    }
                    _ => Err("Not a runnable kind".into()),
                };
                match result {
                    Ok(()) => {
                        self.previews.forget_finished(&id);
                        self.force_poll = true;
                    }
                    Err(e) => toast(widgets, &e),
                }
                self.refresh_review(&id);
            }
            AppMsg::TogglePause => {
                if let Some(id) = self.selected.clone() {
                    let paused = self.store().is_paused(&id);
                    let msg = if paused && self.store().blocked(&id).is_some() {
                        "Resumed. This folder still needs a review before it syncs."
                    } else if paused {
                        "Resumed"
                    } else {
                        "Paused. A running sync finishes first."
                    };
                    if let Err(e) = self.set_paused(&id, !paused, sender, Some(msg.into())) {
                        error_toast(widgets, "Could not change pause state", &e);
                    }
                }
            }
            AppMsg::PauseAll | AppMsg::ResumeAll => {
                let pause = matches!(msg, AppMsg::PauseAll);
                let ids: Vec<String> = self.cfg.jobs.iter().map(|j| j.id.clone()).collect();
                let errors: Vec<String> = ids
                    .iter()
                    .filter_map(|id| self.set_paused(id, pause, sender, None).err())
                    .collect();
                if errors.is_empty() {
                    toast(
                        widgets,
                        if pause {
                            "All folders paused"
                        } else {
                            "All folders resumed"
                        },
                    );
                } else {
                    error_toast(
                        widgets,
                        "Some folders could not be changed",
                        &errors.join("\n"),
                    );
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
                            return CmdMsg::UnitsDone(Err((
                                "Could not stop the run".into(),
                                format!("{e:#}"),
                            )));
                        }
                        if !restart {
                            return CmdMsg::UnitsDone(Ok(Some("Sync stopped".into())));
                        }
                        match may.and_then(|_| units.start_sync(&id).map_err(|e| format!("{e:#}")))
                        {
                            Ok(()) => CmdMsg::UnitsDone(Ok(Some("Sync restarted".into()))),
                            Err(e) => {
                                CmdMsg::UnitsDone(Err(("Stopped, but could not restart".into(), e)))
                            }
                        }
                    });
                    self.force_poll = true;
                }
            }
            AppMsg::OpenLocal => {
                if let Some(job) = self.selected_job() {
                    if let Err(e) = ui::open_uri(&ui::file_uri(&job.local_path)) {
                        toast(widgets, &e);
                    }
                }
            }
            AppMsg::OpenRemote => {
                if let Some(job) = self.selected_job().cloned() {
                    let cfg = self.cfg.clone();
                    toast(widgets, "Looking up the folder on Google Drive\u{2026}");
                    sender.spawn_oneshot_command(move || {
                        CmdMsg::OpenUrl(
                            remote::drive_folder_url(&cfg, &job).map_err(|e| format!("{e:#}")),
                        )
                    });
                }
            }
            AppMsg::ViewLogFor(id) => {
                if let Some(job) = self.cfg.job(&id) {
                    dialogs::log_viewer::open(window, &self.paths, job);
                }
            }
            AppMsg::AlertAction(id) => {
                if self.cfg.job(&id).is_none() {
                    return;
                }
                if self.previews.is_previewing(&id) {
                    sender.input(AppMsg::CancelPreview(id));
                    return;
                }
                if self.preview_ready(&id) {
                    self.open_review(&id, window, sender);
                    return;
                }
                let view = self.views.get(&id);
                if self.wants_choose(&id) {
                    sender.input(AppMsg::OpenChoose(id, true));
                    return;
                }
                if let Some(b) = self.store().blocked(&id) {
                    if b.reason == BlockReason::UnsafeLocalPath {
                        // Only choosing a different folder resolves this one.
                        sender.input(AppMsg::ForJob(id, Box::new(AppMsg::EditJob)));
                    } else {
                        sender.input(AppMsg::StartReview(id, b.reason.recovery_kind()));
                    }
                } else if view.is_some_and(|v| v.status == JobStatus::AuthExpired) {
                    let remote = self.cfg.job(&id).map(|j| j.remote.clone());
                    sender.input(AppMsg::Reauthorize(remote));
                } else if view.is_some_and(|v| v.stalled) {
                    sender.input(AppMsg::ForJob(id, Box::new(AppMsg::RestartNow)));
                } else {
                    sender.input(AppMsg::RowAction(id));
                }
            }
            AppMsg::ForJob(id, inner) => {
                if self.cfg.job(&id).is_none() {
                    return;
                }
                self.selected = Some(id);
                self.update_inner(*inner, sender, widgets, root);
                // The job page always shows the job it was opened for.
                if let Page::Job(p) = &self.page {
                    self.selected = Some(p.clone());
                }
            }
            AppMsg::RowAction(id) => {
                let previewing = self.previews.is_previewing(&id);
                let ready = self.preview_ready(&id);
                let view = self.views.get(&id);
                match row_action(view, previewing, ready) {
                    RowAction::None => {}
                    RowAction::OpenPreview => self.open_review(&id, window, sender),
                    RowAction::Review if ready => self.open_review(&id, window, sender),
                    RowAction::Review if self.wants_choose(&id) => {
                        sender.input(AppMsg::OpenChoose(id, true));
                    }
                    RowAction::Review => {
                        let block = self
                            .store()
                            .blocked(&id)
                            .or_else(|| view.and_then(|v| v.block.clone()));
                        match block {
                            Some(b) if b.reason == BlockReason::UnsafeLocalPath => {
                                sender.input(AppMsg::ForJob(id, Box::new(AppMsg::EditJob)))
                            }
                            Some(b) => {
                                sender.input(AppMsg::StartReview(id, b.reason.recovery_kind()))
                            }
                            None => sender.input(AppMsg::StartReview(id, RunKind::DryRun)),
                        }
                    }
                    RowAction::Retry => {
                        // Retrying goes through every gate again; a pending review
                        // routes to the review instead of running.
                        if let Some(b) = self.store().blocked(&id) {
                            sender.input(AppMsg::StartReview(id, b.reason.recovery_kind()));
                        } else if let Err(e) =
                            self.start_sync(&id, sender, Some("Trying again".into()))
                        {
                            toast(widgets, &e);
                        }
                    }
                    RowAction::Reconnect => {
                        let remote = self.cfg.job(&id).map(|j| j.remote.clone());
                        sender.input(AppMsg::Reauthorize(remote));
                    }
                }
            }
            AppMsg::ShowActivity(filter) => {
                self.activity_filter = filter.filter(|id| self.cfg.job(id).is_some());
                self.page = Page::Activity;
                if widgets.leaflet.is_folded() {
                    widgets.leaflet.set_visible_child(&widgets.content_box);
                }
            }
            AppMsg::DismissTrayNotice => {
                self.tray_notice_dismissed = true;
                if let Err(e) = std::fs::write(tray_notice_marker(&self.paths), b"") {
                    eprintln!("could not remember the dismissed notice: {e}");
                }
            }
            AppMsg::EmptyAction => {
                if self.has_remotes == Some(false) {
                    sender.input(AppMsg::ManageRemotes);
                } else {
                    sender.input(AppMsg::NewJob);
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
                let result = self.save_config().and_then(|_| {
                    sysinfo::set_autostart(&self.paths, autostart, &self.exe)
                        .map_err(|e| format!("{e:#}"))
                });
                match result {
                    Ok(()) => {
                        // Regenerating units reloads systemd: off the UI thread.
                        let cfg = self.cfg.clone();
                        self.units_task(
                            sender,
                            "Could not apply settings",
                            Some("Settings saved".into()),
                            move |u| u.reconcile(&cfg),
                        );
                    }
                    Err(e) => error_toast(widgets, "Could not apply settings", &e),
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
                self.has_remotes = Some(true);
                toast(
                    widgets,
                    &format!("Account \u{201c}{name}\u{201d} connected"),
                );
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
                    let _ = self.start_sync(&id, sender, None);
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
                let allowed = self.may_sync(&id).is_ok()
                    && self.store().load(&id).baseline_established
                    && !self.previews.is_previewing(&id);
                if allowed && self.followups.on_trigger(&id, self.running(&id)) {
                    if let Err(e) = self.start_sync(&id, sender, None) {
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
            AppMsg::QuitRequested => {
                if !root.is_visible() {
                    sender.input(AppMsg::Quit);
                    return;
                }
                let previews = self.previews.active().len();
                let mut body = "File watching stops until you open GDrive RS again. Scheduled syncs keep running on their own timers.".to_string();
                if previews > 0 {
                    body.push_str(&format!(
                        " {} running preview{} will be cancelled.",
                        previews,
                        if previews == 1 { "" } else { "s" }
                    ));
                }
                let tx = sender.input_sender().clone();
                ui::confirm(window, "Quit GDrive RS?", &body, "Quit", false, move || {
                    tx.emit(AppMsg::Quit)
                });
            }
            AppMsg::Quit => {
                self.previews.cancel_all();
                if let Some(t) = self.tray.take() {
                    t.shutdown().wait();
                }
                relm4::main_application().quit();
            }
        }
    }

    fn render(&mut self, w: &mut AppWidgets, sender: &ComponentSender<Self>) {
        self.hide_on_close
            .set(self.cfg.settings.close_to_tray && (self.tray.is_some() || self.relaunch_ok));

        // System banner: problems that affect everything.
        let mut problems = Vec::new();
        if let Some(p) = &self.startup_problem {
            problems.push(p.clone());
        }
        if let Some(e) = &self.systemd_error {
            problems.push(format!("systemd user manager unavailable: {e}"));
        }
        let hides = self.relaunch_ok && self.cfg.settings.close_to_tray;
        if self.tray_error.is_some() && !hides {
            problems.push(
                "No system tray is available. Closing this window quits the app and stops file watching."
                    .into(),
            );
        }
        w.sys_banner.set_visible(!problems.is_empty());
        w.sys_banner_text.set_label(&problems.join("\n\n"));
        // Without a tray the window still hides on close; say so once, dismissibly.
        w.tray_bar
            .set_visible(self.tray_error.is_some() && hides && !self.tray_notice_dismissed);

        // Sidebar and overview rows: rebuilt only when the job list changes, updated in
        // place otherwise so selection and focus survive polling.
        if self.list_dirty {
            ui::clear_list(&w.job_list);
            w.job_rows.clear();
            ui::clear_list(&w.ov.list);
            w.ov.rows.clear();
            w.ov.extras.clear();
            let tx = sender.input_sender().clone();
            for job in &self.cfg.jobs {
                let r = StatusRow::new(job, false);
                w.job_list.append(&r.row);
                w.job_rows.insert(job.id.clone(), r);
                let o = StatusRow::new(job, true);
                o.row.set_activatable(true);
                let menu = JobMenu::new(&tx, &job.id);
                let action = gtk::Button::builder()
                    .valign(gtk::Align::Center)
                    .visible(false)
                    .build();
                {
                    let (tx, id) = (tx.clone(), job.id.clone());
                    action.connect_clicked(move |_| tx.emit(AppMsg::RowAction(id.clone())));
                }
                if let Some(end) = &o.end {
                    end.append(&action);
                    let mb =
                        menu.button(true, &format!("More actions for {}", job.display_label()));
                    mb.add_css_class("flat");
                    end.append(&mb);
                }
                w.ov.list.append(&o.row);
                w.ov.rows.insert(job.id.clone(), o);
                w.ov.extras
                    .insert(job.id.clone(), RowExtras { menu, action });
            }
        }
        let mut states = Vec::new();
        for job in &self.cfg.jobs {
            let id = &job.id;
            let state = self.state_of(id);
            states.push(state);
            let text = self.state_text(id);
            if let Some(r) = w.job_rows.get(id) {
                r.set_state(job, state, &text);
            }
            let view = self.views.get(id);
            if let Some(r) = w.ov.rows.get(id) {
                // The overview's second line is the last successful sync; the state
                // sits at the end of the row with its symbol.
                r.set_state(
                    job,
                    state,
                    &ui::last_synced(view.and_then(|v| v.last_success)),
                );
                let trail = match state {
                    DisplayState::Syncing => text.replace("Syncing \u{b7} ", "Syncing "),
                    _ => state.label().to_string(),
                };
                r.set_trail(&trail);
                // Adaptive: beside the name when the list is wide enough.
                r.set_wide(w.ov.list.width() >= 560);
                if let Some(p) = &r.progress {
                    let stats = view.filter(|v| v.running).and_then(|v| v.stats.as_ref());
                    p.set_visible(state == DisplayState::Syncing);
                    match stats.filter(|s| s.total_bytes > 0) {
                        Some(s) => {
                            p.set_fraction((s.bytes as f64 / s.total_bytes as f64).clamp(0.0, 1.0))
                        }
                        None if state == DisplayState::Syncing => p.pulse(),
                        None => {}
                    }
                }
            }
            if let Some(x) = w.ov.extras.get(id) {
                x.menu.apply(&self.gates(id));
                let act = row_action(
                    view,
                    self.previews.is_previewing(id),
                    self.preview_ready(id),
                );
                x.action.set_visible(act != RowAction::None);
                if act != RowAction::None && x.action.label().as_deref() != Some(act.label()) {
                    x.action.set_label(act.label());
                    x.action.set_tooltip_text(Some(&format!(
                        "{} {}",
                        act.label(),
                        job.display_label()
                    )));
                }
            }
        }

        // Navigation selection follows the page.
        let select = |list: &gtk::ListBox, name: Option<&str>| match name.and_then(|n| {
            let mut c = list.first_child();
            while let Some(row) = c {
                if row.widget_name() == n {
                    return row.downcast::<gtk::ListBoxRow>().ok();
                }
                c = row.next_sibling();
            }
            None
        }) {
            Some(row) => {
                if !row.is_selected() {
                    list.select_row(Some(&row));
                }
            }
            None => {
                if list.selected_row().is_some() {
                    list.unselect_all();
                }
            }
        };
        let job_page = match &self.page {
            Page::Job(id) if self.cfg.job(id).is_some() => Some(id.clone()),
            _ => None,
        };
        if matches!(self.page, Page::Job(_)) && job_page.is_none() {
            self.page = Page::Overview;
        }
        select(
            &w.nav_top,
            (self.page == Page::Overview).then_some("overview"),
        );
        select(&w.job_list, job_page.as_deref());
        select(
            &w.nav_activity,
            (self.page == Page::Activity && self.activity_filter.is_none()).then_some("activity"),
        );

        // Overview header.
        let (headline, subline) = rollup(&states);
        w.ov.headline.set_label(&headline);
        w.ov.subline.set_label(&subline);
        w.ov.subline.set_visible(!subline.is_empty());
        let (icon, class) = if states.contains(&DisplayState::Syncing) {
            ("view-refresh-symbolic", "state-active")
        } else if states.iter().any(|s| s.needs_attention()) {
            ("dialog-warning-symbolic", "state-warning")
        } else if states.contains(&DisplayState::Previewing) {
            ("view-refresh-symbolic", "state-active")
        } else if !states.is_empty() && states.iter().all(|s| *s == DisplayState::UpToDate) {
            ("object-select-symbolic", "state-ok")
        } else {
            ("folder-remote-symbolic", "state-neutral")
        };
        w.ov.icon.set_icon_name(Some(icon));
        ui::set_state_class(&w.ov.icon, class);
        self.render_overview_extras(w);

        self.render_strip(w, sender);
        if self.page == Page::Activity {
            self.render_activity(w);
        }

        // Page and title.
        let (title, subtitle) = match &self.page {
            Page::Overview => ("Overview".to_string(), String::new()),
            Page::Activity => (
                "Activity".to_string(),
                self.activity_filter
                    .as_deref()
                    .map(|id| self.label_of(id))
                    .unwrap_or_default(),
            ),
            Page::Job(_) => (
                self.selected_job()
                    .map(|j| j.display_label().to_string())
                    .unwrap_or_default(),
                if self.choosing.is_some() {
                    "Choose folders".to_string()
                } else {
                    String::new()
                },
            ),
        };
        w.content_title.set_title(&title);
        w.content_title.set_subtitle(&subtitle);
        let folded = w.leaflet.is_folded();
        w.back_btn.set_visible(folded);

        if self.cfg.jobs.is_empty() && self.page != Page::Activity {
            // One next step: connect an account first if there is none.
            let (t, desc, b) = if self.has_remotes == Some(false) {
                (
                    "Connect Your Google Account",
                    "GDrive RS syncs folders on this computer with Google Drive. Start by connecting the account to sync with.",
                    "Connect Google Account",
                )
            } else {
                (
                    "No Sync Folders Yet",
                    "A sync folder keeps a folder on this computer and a Google Drive folder in sync both ways. You choose what stays out.",
                    "Add Sync Folder",
                )
            };
            w.empty.set_title(t);
            w.empty.set_description(Some(desc));
            w.empty_btn.set_content(b, "list-add-symbolic");
            w.stack.set_visible_child_name("empty");
            return;
        }
        match &self.page {
            Page::Overview => {
                w.stack.set_visible_child_name("overview");
                return;
            }
            Page::Activity => {
                w.stack.set_visible_child_name("activity");
                return;
            }
            Page::Job(id) if self.choosing.as_ref() == Some(id) => {
                w.stack.set_visible_child_name("choose");
                return;
            }
            Page::Job(_) => w.stack.set_visible_child_name("job"),
        }
        let Some(job) = self.selected_job().cloned() else {
            return;
        };
        self.render_job(&job, w);
    }

    /// Overview banner (the first failing job) and recent activity.
    fn render_overview_extras(&mut self, w: &mut AppWidgets) {
        let failing: Vec<&Job> = self
            .cfg
            .jobs
            .iter()
            .filter(|j| self.state_of(&j.id) == DisplayState::Error)
            .collect();
        match failing.first() {
            Some(job) => {
                let view = self.views.get(&job.id);
                let act = row_action(view, false, false);
                let paused = self.store().is_paused(&job.id);
                let text = retry_sentence(view, paused);
                w.ov.banner.show(
                    &job.id,
                    Some(BannerSpec {
                        kind: BannerKind::Error,
                        title: format!("{}: {}", job.display_label(), self.state_text(&job.id)),
                        text,
                        action: (act != RowAction::None).then(|| act.label().to_string()),
                    }),
                );
            }
            None => w.ov.banner.show("", None),
        }

        let mut runs: Vec<(&str, &RunRecord)> = Vec::new();
        for job in &self.cfg.jobs {
            if let Some(v) = self.views.get(&job.id) {
                for r in &v.state.history {
                    runs.push((job.display_label(), r));
                }
            }
        }
        runs.sort_by_key(|a| std::cmp::Reverse(a.1.finished));
        runs.truncate(5);
        let key = runs
            .iter()
            .map(|(l, r)| format!("{l}{:?}", r.finished))
            .collect::<String>();
        if key != w.ov.recent_key {
            w.ov.recent_key = key;
            ui::clear_list(&w.ov.recent);
            for (label, r) in runs {
                w.ov.recent
                    .append(&history_row(&format!("{label}: {}", r.kind.label()), r));
            }
        }
    }

    fn render_job(&self, job: &Job, w: &mut AppWidgets) {
        let id = job.id.clone();
        let store = self.store();
        let view = self.views.get(&id);
        let paused = store.is_paused(&id);
        let previewing = self.previews.is_previewing(&id);
        let preview_ready = self.preview_ready(&id);
        let running = view.is_some_and(|v| v.running);
        let block = view
            .and_then(|v| v.block.clone())
            .or_else(|| store.blocked(&id));
        let gates = self.gates(&id);
        let state = self.state_of(&id);
        let banner = self.job_banner(job, view, block.as_ref(), previewing, preview_ready);
        let watch = self.watch_text(job);
        let preview_text = self.previews.get(&id).map(|t| t.progress_text());
        let preview_sentence = self.previews.get(&id).and_then(|t| match &t.state {
            TaskState::Ready(r) => Some(r.summary.sentence()),
            _ => None,
        });
        let d = &mut w.d;

        // Header: name, paths, Sync Now and the job menu.
        *d.menu.id.borrow_mut() = id.clone();
        d.menu.apply(&gates);
        d.title.set_label(job.display_label());
        d.paths.set_label(&format!(
            "{}  \u{21c4}  {}",
            job.local_path.display(),
            job.remote_spec()
        ));
        let reason = gates.sync_now.err();
        d.sync_btn.set_sensitive(reason.is_none());
        d.sync_btn
            .set_tooltip_text(Some(reason.unwrap_or("Sync this folder now")));
        d.sync_reason.set_label(reason.unwrap_or_default());
        d.sync_reason.set_visible(reason.is_some());
        d.banner.show(&id, banner);

        // Status card.
        let (headline, detail) = match view {
            Some(v) if v.running => (v.headline.clone(), v.detail.clone()),
            _ if previewing => (
                "Previewing changes".to_string(),
                format!(
                    "{}\nYou can keep using the app. Nothing syncs until you review it.",
                    preview_text.unwrap_or_default()
                ),
            ),
            _ if preview_ready => (
                "Preview ready".to_string(),
                format!(
                    "{} Nothing changes until you confirm.",
                    preview_sentence.unwrap_or_default()
                ),
            ),
            // The banner explains blocks and failures; the card says what that means
            // for syncing, without repeating it or showing rclone's wording.
            Some(_) if block.is_some() => (
                "Waiting for your review".to_string(),
                "Nothing syncs automatically until you review and confirm.".to_string(),
            ),
            Some(v) if v.status == JobStatus::AuthExpired => {
                ("Waiting for you to reconnect".to_string(), String::new())
            }
            Some(v) if v.status == JobStatus::Offline => {
                ("Waiting for a connection".to_string(), String::new())
            }
            Some(_) if state == DisplayState::Error => ("Sync failed".to_string(), String::new()),
            Some(v) => (v.headline.clone(), v.detail.clone()),
            None => ("Checking status\u{2026}".into(), String::new()),
        };
        let running_now = view.is_some_and(|v| v.running);
        d.card_actions
            .set_visible(!running_now && (previewing || preview_ready));
        if previewing {
            d.card_action.set_label("Cancel Preview");
            d.card_action.remove_css_class("suggested-action");
        } else if preview_ready {
            d.card_action.set_label("Review\u{2026}");
            d.card_action.add_css_class("suggested-action");
        }
        d.status_icon.set_icon_name(Some(state.icon_name()));
        ui::set_state_class(&d.status_icon, state.css_class());
        d.headline.set_label(&headline);
        d.detail.set_label(&detail);
        d.detail.set_visible(!detail.is_empty());
        d.f_last
            .set_label(&format_time(view.and_then(|v| v.last_success)));
        d.f_next
            .set_label(&next_run_text(view, paused, running, block.is_some()));
        d.f_watch.set_label(&watch);
        let stats = view.and_then(|v| v.stats.as_ref()).filter(|_| running);
        d.progress.set_visible(running);
        d.active_grid.set_visible(running);
        if running {
            let known = stats.filter(|s| s.total_bytes > 0);
            match known {
                Some(s) => {
                    let f = (s.bytes as f64 / s.total_bytes as f64).clamp(0.0, 1.0);
                    d.progress.set_fraction(f);
                    d.f_bytes.set_label(&format!(
                        "{} of {} ({}%)",
                        human_bytes(s.bytes as f64),
                        human_bytes(s.total_bytes as f64),
                        (f * 100.0).round() as u32
                    ));
                }
                None => {
                    d.progress.pulse();
                    d.f_bytes.set_label(&match stats {
                        Some(s) if s.bytes > 0 => format!("{} so far", human_bytes(s.bytes as f64)),
                        _ => "Comparing both sides\u{2026}".to_string(),
                    });
                }
            }
            d.f_speed.set_label(
                &stats
                    .filter(|s| s.speed > 0.0)
                    .map(|s| format!("{}/s", human_bytes(s.speed)))
                    .unwrap_or_else(|| "Not known yet".into()),
            );
            d.f_eta.set_label(
                &known
                    .and_then(|s| s.eta)
                    .map(human_duration)
                    .unwrap_or_else(|| "Not known yet".into()),
            );
        }

        // Live transfers, updated in place while the same files move.
        let items: Vec<&Transferring> = stats
            .map(|s| s.transferring.iter().collect())
            .unwrap_or_default();
        let same = items.len() == d.transfer_rows.len()
            && items
                .iter()
                .zip(&d.transfer_rows)
                .all(|(t, r)| t.name == r.name);
        if !same {
            ui::clear_list(&d.transfers);
            d.transfer_rows.clear();
            for t in &items {
                let r = TransferRow::new(&t.name);
                d.transfers.append(&r.row);
                d.transfer_rows.push(r);
            }
        }
        for (r, t) in d.transfer_rows.iter().zip(&items) {
            r.update(t);
        }
        d.transfers_box.set_visible(running && !items.is_empty());

        // Completed this run: direction and size.
        let done: Vec<&TransferredItem> = view
            .filter(|_| running)
            .map(|v| v.transferred.iter().filter(|t| !t.checked).collect())
            .unwrap_or_default();
        let key = format!(
            "{id}|{}|{}",
            done.len(),
            done.first().map(|t| t.name.as_str()).unwrap_or_default()
        );
        if key != d.recent_key {
            d.recent_key = key;
            ui::clear_list(&d.recent);
            for t in done.iter().take(30) {
                let dir = t.direction();
                let ok = t.error.is_empty();
                let row = adw::ActionRow::builder()
                    .title(gtk::glib::markup_escape_text(&t.name).as_str())
                    .subtitle(if ok {
                        format!("{} \u{b7} {}", dir.done_label(), human_bytes(t.size as f64))
                    } else {
                        "Could not be copied. Details are in View Log.".to_string()
                    })
                    .build();
                let img = gtk::Image::from_icon_name(if ok {
                    dir.icon_name()
                } else {
                    "dialog-error-symbolic"
                });
                if !ok {
                    img.add_css_class("state-error");
                }
                row.add_prefix(&img);
                d.recent.append(&row);
            }
        }
        d.recent_box.set_visible(running && !done.is_empty());

        // This job's recent activity.
        let history: Vec<&RunRecord> = view
            .map(|v| v.state.history.iter().collect())
            .unwrap_or_default();
        let key = format!(
            "{id}|{}|{:?}",
            history.len(),
            history.last().map(|r| r.finished)
        );
        if key != d.history_key {
            d.history_key = key;
            ui::clear_list(&d.history);
            for r in history.iter().rev().take(5) {
                d.history.append(&history_row(r.kind.label(), r));
            }
        }
    }

    /// The one banner on a job page: a running or ready preview replaces the block
    /// banner (the block itself stays); then the block, an expired account, a stall
    /// and finally a failed run.
    fn job_banner(
        &self,
        job: &Job,
        view: Option<&JobView>,
        block: Option<&Block>,
        previewing: bool,
        preview_ready: bool,
    ) -> Option<BannerSpec> {
        let running = view.is_some_and(|v| v.running);
        if running {
            return None;
        }
        let spec = |kind, title: &str, text: String, action: &str| BannerSpec {
            kind,
            title: title.to_string(),
            text,
            action: (!action.is_empty()).then(|| action.to_string()),
        };
        if previewing || preview_ready {
            // The status card shows the preview, with its own actions.
            return None;
        }
        if let Some(b) = block {
            let action = match b.reason {
                BlockReason::NeedsBaseline if self.wants_choose(&job.id) => {
                    "Choose Folders\u{2026}"
                }
                BlockReason::NeedsBaseline if !self.store().load(&job.id).baseline_established => {
                    "Review First Sync\u{2026}"
                }
                r => r.action_label(),
            };
            // A pending first or post-filter review is a decision, and the daily
            // upload limit is a wait; neither is a failure.
            let kind = if matches!(
                b.reason,
                BlockReason::NeedsBaseline | BlockReason::FiltersChanged | BlockReason::UploadLimit
            ) {
                BannerKind::Warning
            } else {
                BannerKind::Error
            };
            // Google's raw quota error is in the log, not the banner.
            let text = if b.reason == BlockReason::UploadLimit {
                b.reason.advice().to_string()
            } else {
                format!("{} {}", b.message, b.reason.advice())
            };
            return Some(spec(kind, b.reason.title(), text, action));
        }
        let v = view?;
        if v.status == JobStatus::AuthExpired {
            return Some(spec(
                BannerKind::Error,
                "Account needs reconnecting",
                format!(
                    "Google no longer accepts the sign-in for \u{201c}{}\u{201d}. Reconnect it in your browser.",
                    job.remote
                ),
                "Reconnect\u{2026}",
            ));
        }
        if v.stalled {
            return Some(spec(
                BannerKind::Warning,
                "The sync is not making progress",
                format!(
                    "No transfer progress for {} minutes.",
                    self.cfg.settings.stall_timeout_minutes
                ),
                "Restart Now",
            ));
        }
        if self.state_of(&job.id) == DisplayState::Error {
            let failures = v.state.consecutive_failures;
            let mut text = failure_sentence(Some(v));
            if failures > 1 {
                text.push_str(&format!(" {failures} runs in a row have failed."));
            }
            return Some(spec(
                BannerKind::Error,
                &self.state_text(&job.id),
                text,
                "Retry",
            ));
        }
        None
    }

    fn watch_text(&self, job: &Job) -> String {
        if !job.watch_enabled {
            "Off (timer only)".to_string()
        } else if let Some(p) = self.watch_problems.get(&job.id) {
            format!("Problem: {p}")
        } else if let Some(wt) = self.watchers.get(&job.id) {
            let pending = if self.followups.is_pending(&job.id) {
                ", follow-up run queued"
            } else {
                ""
            };
            format!("Watching {} folders{pending}", wt.watched_dir_count())
        } else {
            "Not running (local folder missing?)".into()
        }
    }

    /// Gates for the job header, its menu and the overview row menu. A running or
    /// ready preview hides Preview Changes so only Cancel or Review competes.
    fn gates(&self, id: &str) -> JobGates {
        let view = self.views.get(id);
        let store = self.store();
        let previewing = self.previews.is_previewing(id);
        let mut g = job_gates(GateInput {
            known: view.is_some(),
            running: view.is_some_and(|v| v.running),
            previewing,
            paused: store.is_paused(id),
            blocked: store.blocked(id).is_some() || view.is_some_and(|v| v.block.is_some()),
        });
        if previewing || self.preview_ready(id) {
            g.preview = false;
        }
        g
    }

    /// The background task strip: hidden when nothing runs, one chip for one task, a
    /// chooser for several. Rebuilt only when the set of tasks changes.
    fn render_strip(&self, w: &mut AppWidgets, sender: &ComponentSender<Self>) {
        let active = self.previews.active();
        let ids: Vec<String> = active.iter().map(|t| t.job_id.clone()).collect();
        let text_of = |id: &str| {
            let t = self
                .previews
                .get(id)
                .map(|t| t.progress_text())
                .unwrap_or_default();
            format!(
                "<b>{}</b> \u{b7} {}",
                gtk::glib::markup_escape_text(&self.label_of(id)),
                gtk::glib::markup_escape_text(&t)
            )
        };
        let s = &mut w.strip;
        if ids != s.ids {
            while let Some(c) = s.bar.first_child() {
                s.bar.remove(&c);
            }
            s.labels.clear();
            s.main = None;
            let tx = sender.input_sender().clone();
            if ids.len() == 1 {
                let spinner = gtk::Spinner::builder().spinning(true).build();
                let label = gtk::Label::new(None);
                label.set_ellipsize(gtk::pango::EllipsizeMode::End);
                let hb = gtk::Box::builder().spacing(8).build();
                hb.append(&spinner);
                hb.append(&label);
                hb.append(&gtk::Image::from_icon_name("go-next-symbolic"));
                let b = gtk::Button::builder().child(&hb).build();
                b.add_css_class("task-chip");
                b.set_tooltip_text(Some("Open this preview"));
                let id = ids[0].clone();
                b.connect_clicked(move |_| tx.emit(AppMsg::OpenPreview(id.clone())));
                s.bar.append(&b);
                s.main = Some(label);
            } else if ids.len() > 1 {
                let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
                for id in &ids {
                    let label = gtk::Label::builder().xalign(0.0).build();
                    let b = gtk::Button::builder().child(&label).build();
                    b.add_css_class("flat");
                    let (tx, id2) = (tx.clone(), id.clone());
                    b.connect_clicked(move |_| tx.emit(AppMsg::OpenPreview(id2.clone())));
                    list.append(&b);
                    s.labels.push(label);
                }
                let pop = gtk::Popover::builder().child(&list).build();
                let spinner = gtk::Spinner::builder().spinning(true).build();
                let label = gtk::Label::new(None);
                let hb = gtk::Box::builder().spacing(8).build();
                hb.append(&spinner);
                hb.append(&label);
                hb.append(&gtk::Image::from_icon_name("pan-up-symbolic"));
                let mb = gtk::MenuButton::builder().child(&hb).popover(&pop).build();
                mb.add_css_class("task-chip");
                mb.set_tooltip_text(Some("Choose a preview to open"));
                s.bar.append(&mb);
                label.set_label(&format!("{} previews running", ids.len()));
            }
            s.ids = ids.clone();
        }
        s.bar.set_visible(!ids.is_empty());
        if let Some(l) = &s.main {
            l.set_markup(&text_of(&ids[0]));
        }
        for (l, id) in s.labels.iter().zip(&ids) {
            l.set_markup(&text_of(id));
        }
    }

    /// Activity: run history in plain words, newest first, for every job or one.
    fn render_activity(&mut self, w: &mut AppWidgets) {
        let filter = self.activity_filter.clone();
        let mut runs: Vec<(&str, &RunRecord)> = Vec::new();
        for job in &self.cfg.jobs {
            if filter.as_deref().is_some_and(|f| f != job.id) {
                continue;
            }
            if let Some(v) = self.views.get(&job.id) {
                for r in &v.state.history {
                    runs.push((job.display_label(), r));
                }
            }
        }
        runs.sort_by_key(|a| std::cmp::Reverse(a.1.finished));
        runs.truncate(100);
        let key = format!(
            "{:?}|{}|{:?}",
            filter,
            runs.len(),
            runs.first().map(|r| r.1.finished)
        );
        w.act.title.set_label(&match &filter {
            Some(id) => format!("Activity for {}", self.label_of(id)),
            None => "Recent activity".to_string(),
        });
        w.act
            .stack
            .set_visible_child_name(if runs.is_empty() { "empty" } else { "list" });
        if key == self.activity_key {
            return;
        }
        self.activity_key = key;
        ui::clear_list(&w.act.list);
        for (label, r) in runs {
            let title = if filter.is_some() {
                r.kind.label().to_string()
            } else {
                format!("{label}: {}", r.kind.label())
            };
            w.act.list.append(&history_row(&title, r));
        }
    }
}

fn fact(grid: &gtk::Grid, row: i32, col: i32, name: &str) -> gtk::Label {
    let n = ui::dim_label(name);
    n.add_css_class("caption");
    let v = gtk::Label::builder()
        .label("...")
        .xalign(0.0)
        .wrap(true)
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
    let h = ui::heading(title);
    h.add_css_class("section-heading");
    b.append(&h);
    b.append(child);
    b
}

/// A section whose heading carries a flat link button at its end ("View All").
fn section_with_link(
    title: &str,
    link: &str,
    child: &impl IsA<gtk::Widget>,
    on_link: impl Fn() + 'static,
) -> gtk::Box {
    let h = ui::heading(title);
    h.add_css_class("section-heading");
    h.set_hexpand(true);
    let l = gtk::Button::with_label(link);
    l.add_css_class("flat");
    l.connect_clicked(move |_| on_link());
    let head = gtk::Box::builder().spacing(6).build();
    head.append(&h);
    head.append(&l);
    let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
    b.append(&head);
    b.append(child);
    b
}

/// Marker file that remembers the dismissed no-tray notice.
fn tray_notice_marker(paths: &AppPaths) -> PathBuf {
    paths.config_dir.join("tray-notice-dismissed")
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
            .title(DISPLAY_NAME)
            .default_width(1100)
            .default_height(800)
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

        // App menu: global actions only. Job actions live on the job page.
        let menu = gtk::gio::Menu::new();
        let global = gtk::gio::Menu::new();
        global.append(Some("Pause All"), Some("win.pause-all"));
        global.append(Some("Resume All"), Some("win.resume-all"));
        menu.append_section(None, &global);
        let other = gtk::gio::Menu::new();
        other.append(Some("Connected Accounts"), Some("win.remotes"));
        other.append(Some("Preferences"), Some("win.settings"));
        other.append(Some("About GDrive RS"), Some("win.about"));
        other.append(Some("Quit"), Some("win.quit"));
        menu.append_section(None, &other);
        let menu_btn = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .tooltip_text("Main menu")
            .build();
        for (name, msg) in [
            ("remotes", (|| AppMsg::ManageRemotes) as fn() -> AppMsg),
            ("settings", || AppMsg::OpenSettings),
            ("pause-all", || AppMsg::PauseAll),
            ("resume-all", || AppMsg::ResumeAll),
            ("about", || AppMsg::OpenAbout),
            ("quit", || AppMsg::QuitRequested),
        ] {
            let action = gtk::gio::SimpleAction::new(name, None);
            let tx = tx.clone();
            action.connect_activate(move |_, _| tx.emit(msg()));
            root.add_action(&action);
        }
        // Toast buttons open a job's preview.
        let open_preview =
            gtk::gio::SimpleAction::new("open-preview", Some(gtk::glib::VariantTy::STRING));
        {
            let tx = tx.clone();
            open_preview.connect_activate(move |_, v| {
                if let Some(id) = v.and_then(|v| v.get::<String>()) {
                    tx.emit(AppMsg::OpenPreview(id));
                }
            });
        }
        root.add_action(&open_preview);
        let close_action = gtk::gio::SimpleAction::new("close", None);
        {
            let root = root.clone();
            close_action.connect_activate(move |_, _| {
                root.close();
            });
        }
        root.add_action(&close_action);
        relm4::main_application().set_accels_for_action("win.close", &["<Control>w"]);
        relm4::main_application().set_accels_for_action("win.quit", &["<Control>q"]);

        // Sidebar: Overview, Sync folders (+ Add), job rows, Activity, then accounts
        // and settings at the bottom.
        let nav_row = |name: &str, label: &str, icon: &str| {
            let hb = gtk::Box::builder()
                .spacing(12)
                .margin_start(6)
                .margin_end(6)
                .margin_top(6)
                .margin_bottom(6)
                .build();
            hb.append(&gtk::Image::from_icon_name(icon));
            hb.append(&gtk::Label::builder().label(label).xalign(0.0).build());
            let row = gtk::ListBoxRow::builder().child(&hb).build();
            row.set_widget_name(name);
            row
        };
        let nav_list = |rows: &[gtk::ListBoxRow]| {
            let l = gtk::ListBox::builder()
                .selection_mode(gtk::SelectionMode::Single)
                .build();
            l.add_css_class("navigation-sidebar");
            for r in rows {
                l.append(r);
            }
            l
        };
        let nav_top = nav_list(&[nav_row("overview", "Overview", "go-home-symbolic")]);
        let nav_activity = nav_list(&[nav_row(
            "activity",
            "Activity",
            "document-open-recent-symbolic",
        )]);
        for l in [&nav_top, &nav_activity] {
            let tx = tx.clone();
            l.connect_row_activated(move |_, row| {
                tx.emit(AppMsg::Navigate(match row.widget_name().as_str() {
                    "activity" => Page::Activity,
                    _ => Page::Overview,
                }));
            });
        }
        let job_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .build();
        job_list.add_css_class("navigation-sidebar");
        job_list.add_css_class("job-list");
        job_list.update_property(&[gtk::accessible::Property::Label("Sync folders")]);
        {
            let tx = tx.clone();
            job_list.connect_row_activated(move |_, row| {
                tx.emit(AppMsg::Navigate(Page::Job(row.widget_name().to_string())));
            });
        }
        let section_label = gtk::Label::builder()
            .label("Sync folders")
            .xalign(0.0)
            .hexpand(true)
            .build();
        section_label.add_css_class("heading");
        section_label.add_css_class("dim-label");
        let add_btn = gtk::Button::from_icon_name("list-add-symbolic");
        add_btn.add_css_class("flat");
        add_btn.set_tooltip_text(Some("Add sync folder"));
        add_btn.update_property(&[gtk::accessible::Property::Label("Add sync folder")]);
        {
            let tx = tx.clone();
            add_btn.connect_clicked(move |_| tx.emit(AppMsg::NewJob));
        }
        let section_row = gtk::Box::builder().spacing(6).build();
        section_row.add_css_class("sidebar-section");
        section_row.append(&section_label);
        section_row.append(&add_btn);

        let nav_scroll_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        nav_scroll_box.append(&nav_top);
        nav_scroll_box.append(&section_row);
        nav_scroll_box.append(&job_list);
        let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
        sep.set_margin_start(12);
        sep.set_margin_end(12);
        sep.set_margin_top(6);
        sep.set_margin_bottom(6);
        nav_scroll_box.append(&sep);
        nav_scroll_box.append(&nav_activity);
        let sidebar_scroll = gtk::ScrolledWindow::builder()
            .child(&nav_scroll_box)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();

        let nav_bottom = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .build();
        nav_bottom.add_css_class("navigation-sidebar");
        nav_bottom.append(&nav_row(
            "accounts",
            "Connected accounts",
            "avatar-default-symbolic",
        ));
        nav_bottom.append(&nav_row(
            "settings",
            "Settings",
            "preferences-system-symbolic",
        ));
        {
            let tx = tx.clone();
            nav_bottom.connect_row_activated(move |_, row| {
                tx.emit(match row.widget_name().as_str() {
                    "accounts" => AppMsg::ManageRemotes,
                    _ => AppMsg::OpenSettings,
                });
            });
        }
        let brand = gtk::Box::builder().spacing(8).build();
        let brand_icon = gtk::Image::from_icon_name(APP_ID);
        brand_icon.set_pixel_size(20);
        brand.append(&brand_icon);
        let brand_label = gtk::Label::new(Some(DISPLAY_NAME));
        brand_label.add_css_class("heading");
        brand.append(&brand_label);
        let sidebar_header = adw::HeaderBar::builder()
            .title_widget(&brand)
            .show_end_title_buttons(false)
            .build();
        let sidebar_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sidebar_box.set_width_request(250);
        // Children such as the section heading expand; the sidebar itself must not.
        sidebar_box.set_hexpand(false);
        sidebar_box.append(&sidebar_header);
        sidebar_box.append(&sidebar_scroll);
        sidebar_box.append(&nav_bottom);

        // Job page: header with paths, Sync Now and the job menu, one banner, the
        // status card, transfers and this job's recent activity.
        let title = gtk::Label::builder().xalign(0.0).wrap(true).build();
        title.add_css_class("title-1");
        let paths_label = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .build();
        paths_label.add_css_class("dim-label");
        let titles = gtk::Box::new(gtk::Orientation::Vertical, 4);
        titles.set_hexpand(true);
        titles.append(&title);
        titles.append(&paths_label);
        let sync_btn = button("Sync Now", "view-refresh-symbolic", &tx, || AppMsg::SyncNow);
        sync_btn.add_css_class("suggested-action");
        sync_btn.set_valign(gtk::Align::Center);
        let job_menu = JobMenu::new(&tx, "");
        let job_menu_btn = job_menu.button(false, "More actions for this folder");
        let head_actions = gtk::Box::builder()
            .spacing(6)
            .valign(gtk::Align::Start)
            .build();
        head_actions.append(&sync_btn);
        head_actions.append(&job_menu_btn);
        let head = gtk::Box::builder().spacing(12).build();
        head.append(&titles);
        head.append(&head_actions);
        let sync_reason = ui::dim_label("");
        sync_reason.add_css_class("caption");
        sync_reason.set_xalign(1.0);
        sync_reason.set_visible(false);
        let job_banner = Banner::new(&tx);

        let status_icon = gtk::Image::builder()
            .pixel_size(32)
            .icon_name("content-loading-symbolic")
            .build();
        let headline = gtk::Label::builder().xalign(0.0).wrap(true).build();
        headline.add_css_class("title-3");
        let detail = gtk::Label::builder().xalign(0.0).wrap(true).build();
        let status_text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        status_text.append(&headline);
        status_text.append(&detail);
        let status_top = gtk::Box::builder().spacing(12).build();
        status_top.append(&status_icon);
        status_top.append(&status_text);
        let progress = gtk::ProgressBar::builder().visible(false).build();
        let grid = gtk::Grid::builder()
            .column_spacing(24)
            .row_spacing(12)
            .column_homogeneous(true)
            .build();
        let f_last = fact(&grid, 0, 0, "Last successful sync");
        let f_next = fact(&grid, 0, 1, "Next scheduled run");
        let f_watch = fact(&grid, 0, 2, "File watching");
        let active_grid = gtk::Grid::builder()
            .column_spacing(24)
            .row_spacing(12)
            .column_homogeneous(true)
            .visible(false)
            .build();
        let f_bytes = fact(&active_grid, 0, 0, "Transferred");
        let f_speed = fact(&active_grid, 0, 1, "Speed");
        let f_eta = fact(&active_grid, 0, 2, "Time left");
        let card = gtk::Box::new(gtk::Orientation::Vertical, 14);
        card.add_css_class("card");
        card.add_css_class("status-card");
        card.append(&status_top);
        // A running or ready preview lives here, not in a separate banner.
        let card_action = gtk::Button::new();
        card_action.add_css_class("pill");
        let card_log = gtk::Button::with_label("View Log");
        card_log.add_css_class("flat");
        let card_actions = gtk::Box::builder().spacing(8).visible(false).build();
        card_actions.add_css_class("banner-actions");
        card_actions.append(&card_action);
        card_actions.append(&card_log);
        {
            let (tx, id) = (tx.clone(), job_menu.id.clone());
            card_action.connect_clicked(move |_| tx.emit(AppMsg::AlertAction(id.borrow().clone())));
        }
        {
            let (tx, id) = (tx.clone(), job_menu.id.clone());
            card_log.connect_clicked(move |_| tx.emit(AppMsg::ViewLogFor(id.borrow().clone())));
        }
        card.append(&card_actions);
        card.append(&progress);
        card.append(&active_grid);
        card.append(&grid);

        let transfers = boxed_list("No active transfers");
        let transfers_box = section("Live transfers", &transfers);
        transfers_box.set_visible(false);
        let recent = boxed_list("Nothing transferred yet in this run");
        let recent_box = section("Completed this run", &recent);
        recent_box.set_visible(false);
        let history = boxed_list("No runs yet");
        let history_box = section_with_link("Activity", "View All", &history, {
            let tx = tx.clone();
            let menu_id = job_menu.id.clone();
            move || tx.emit(AppMsg::ShowActivity(Some(menu_id.borrow().clone())))
        });

        let dash = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();
        let head_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        head_box.append(&head);
        head_box.append(&sync_reason);
        for wdg in [
            head_box.upcast_ref::<gtk::Widget>(),
            job_banner.bx.upcast_ref(),
            card.upcast_ref(),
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
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();

        let empty_btn = button("Add Sync Folder", "list-add-symbolic", &tx, || {
            AppMsg::EmptyAction
        });
        empty_btn.add_css_class("suggested-action");
        empty_btn.add_css_class("pill");
        empty_btn.set_halign(gtk::Align::Center);
        let empty = adw::StatusPage::builder()
            .icon_name("folder-remote-symbolic")
            .title("No Sync Folders Yet")
            .child(&empty_btn)
            .build();

        // Overview page.
        let ov_icon = gtk::Image::builder()
            .icon_name("folder-remote-symbolic")
            .pixel_size(48)
            .build();
        let ov_headline = gtk::Label::builder().xalign(0.0).wrap(true).build();
        ov_headline.add_css_class("title-1");
        let ov_subline = ui::dim_label("");
        let ov_text = gtk::Box::new(gtk::Orientation::Vertical, 4);
        ov_text.set_valign(gtk::Align::Center);
        ov_text.append(&ov_headline);
        ov_text.append(&ov_subline);
        let ov_head = gtk::Box::builder().spacing(18).build();
        ov_head.append(&ov_icon);
        ov_head.append(&ov_text);
        let ov_banner = Banner::compact(&tx);
        let ov_list = boxed_list("No sync folders");
        ov_list.set_selection_mode(gtk::SelectionMode::None);
        {
            let tx = tx.clone();
            ov_list.connect_row_activated(move |_, row| {
                tx.emit(AppMsg::Navigate(Page::Job(row.widget_name().to_string())));
            });
        }
        let ov_recent = boxed_list("No activity yet");
        let ov_recent_box = section_with_link("Recent activity", "View All", &ov_recent, {
            let tx = tx.clone();
            move || tx.emit(AppMsg::ShowActivity(None))
        });
        let ov_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(24)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();
        ov_box.append(&ov_head);
        ov_box.append(&ov_banner.bx);
        ov_box.append(&section("Sync folders", &ov_list));
        ov_box.append(&ov_recent_box);
        let ov_scroll = gtk::ScrolledWindow::builder()
            .child(
                &adw::Clamp::builder()
                    .maximum_size(900)
                    .child(&ov_box)
                    .build(),
            )
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();

        // Activity page.
        let act_list = boxed_list("No activity yet");
        let act_title = ui::heading("Recent activity");
        act_title.add_css_class("section-heading");
        let act_list_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        act_list_box.append(&act_title);
        act_list_box.append(&act_list);
        let act_empty = adw::StatusPage::builder()
            .icon_name("document-open-recent-symbolic")
            .title("No Activity Yet")
            .description("Finished syncs and their results show up here.")
            .build();
        let act_stack = gtk::Stack::new();
        act_stack.add_named(&act_list_box, Some("list"));
        act_stack.add_named(&act_empty, Some("empty"));
        let act_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();
        act_box.append(&act_stack);
        let act_scroll = gtk::ScrolledWindow::builder()
            .child(
                &adw::Clamp::builder()
                    .maximum_size(900)
                    .child(&act_box)
                    .build(),
            )
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();

        let stack = gtk::Stack::new();
        stack.set_vexpand(true);
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&ov_scroll, Some("overview"));
        stack.add_named(&dash_scroll, Some("job"));
        stack.add_named(&act_scroll, Some("activity"));
        let choose = ChoosePage::new(&tx);
        stack.add_named(&choose.root, Some("choose"));

        // Informational, dismissible notice when there is no tray but closing hides.
        let tray_text = ui::label(
            "GDrive RS will continue running in the background when closed. Reopen it from your application launcher.",
        );
        tray_text.set_hexpand(true);
        let tray_close = gtk::Button::from_icon_name("window-close-symbolic");
        tray_close.add_css_class("flat");
        tray_close.add_css_class("circular");
        tray_close.set_valign(gtk::Align::Center);
        tray_close.set_tooltip_text(Some("Dismiss"));
        tray_close.update_property(&[gtk::accessible::Property::Label("Dismiss this notice")]);
        {
            let tx = tx.clone();
            tray_close.connect_clicked(move |_| tx.emit(AppMsg::DismissTrayNotice));
        }
        let tray_bar = gtk::Box::builder().spacing(12).visible(false).build();
        tray_bar.add_css_class("alert-box");
        tray_bar.add_css_class("info");
        tray_bar.set_margin_start(12);
        tray_bar.set_margin_end(12);
        tray_bar.set_margin_top(12);
        tray_bar.append(&gtk::Image::from_icon_name("dialog-information-symbolic"));
        tray_bar.append(&tray_text);
        tray_bar.append(&tray_close);

        let sys_banner_text = ui::label("");
        let sys_banner = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sys_banner.add_css_class("alert-box");
        sys_banner.set_margin_start(12);
        sys_banner.set_margin_end(12);
        sys_banner.set_margin_top(12);
        sys_banner.append(&sys_banner_text);
        sys_banner.set_visible(false);

        let strip_bar = gtk::Box::builder().spacing(8).visible(false).build();
        strip_bar.add_css_class("task-strip");

        let content_title = adw::WindowTitle::new("Overview", "");
        let content_header = adw::HeaderBar::builder()
            .title_widget(&content_title)
            .build();
        let back_btn = gtk::Button::from_icon_name("go-previous-symbolic");
        back_btn.set_tooltip_text(Some("Back"));
        back_btn.set_visible(false);
        {
            let tx = tx.clone();
            back_btn.connect_clicked(move |_| tx.emit(AppMsg::NavigateBack));
        }
        content_header.pack_start(&back_btn);
        content_header.pack_end(&menu_btn);

        let content_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content_box.set_hexpand(true);
        content_box.set_width_request(360);
        content_box.append(&content_header);
        content_box.append(&sys_banner);
        content_box.append(&tray_bar);
        content_box.append(&stack);
        content_box.append(&strip_bar);

        // Two panes side by side; one pane with Back when the window is narrow.
        let leaflet = adw::Leaflet::builder().can_navigate_back(true).build();
        leaflet.append(&sidebar_box);
        let divider = gtk::Separator::new(gtk::Orientation::Vertical);
        leaflet.append(&divider).set_navigatable(false);
        leaflet.append(&content_box);
        {
            let (sh, ch, back, cb) = (
                sidebar_header.clone(),
                content_header.clone(),
                back_btn.clone(),
                content_box.clone(),
            );
            leaflet.connect_folded_notify(move |l| {
                let folded = l.is_folded();
                if folded {
                    // Keep the page that was open instead of falling back to the list.
                    l.set_visible_child(&cb);
                }
                sh.set_show_end_title_buttons(folded);
                ch.set_show_start_title_buttons(!folded);
                back.set_visible(folded);
            });
        }
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&leaflet));
        root.set_content(Some(&toasts));

        // Tray.
        let (tray, tray_error) = match tray::spawn(tx.clone()) {
            Ok(h) => (Some(h), None),
            Err(e) => {
                eprintln!("system tray unavailable: {e}");
                (None, Some(e))
            }
        };
        // Relaunching presents this window only if the app owns its bus name; without
        // that, hiding the window would strand the app, so it is not allowed then.
        let gapp = relm4::main_application();
        let relaunch_ok =
            gapp.is_registered() && !gapp.is_remote() && gapp.dbus_connection().is_some();

        // Closing hides the window when the app can be reopened (tray or relaunch).
        let hide_on_close = Rc::new(Cell::new(false));
        let told_hidden = Rc::new(Cell::new(false));
        {
            let hide = hide_on_close.clone();
            let told = told_hidden.clone();
            let has_tray = tray.is_some();
            root.connect_close_request(move |w| {
                if hide.get() {
                    w.set_visible(false);
                    if !has_tray && !told.replace(true) {
                        notify::send(
                            "GDrive RS is still running",
                            "Open it again from your app launcher. Use Quit in the menu to stop it.",
                            false,
                        );
                    }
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
            gapp.connect_activate(move |_| {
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
                        "{line} is too old: two-way sync needs rclone {}.{} or newer.",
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
                let remotes = remote::list_remotes(&cfg).ok().map(|r| !r.is_empty());
                CmdMsg::Startup {
                    version,
                    reconcile,
                    remotes,
                }
            });
        }

        let tray_notice_dismissed = tray_notice_marker(&paths).exists();
        let mut model = App {
            page: Page::Overview,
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
            relaunch_ok,
            poll_in_flight: false,
            last_poll: None,
            force_poll: true,
            systemd_error: None,
            startup_problem,
            rclone_version: None,
            list_dirty: true,
            activity_key: String::new(),
            activity_filter: None,
            has_remotes: None,
            tray_notice_dismissed,
            hide_on_close,
            previews: PreviewManager::default(),
            review_windows: HashMap::new(),
            deleting: Vec::new(),
            choosing: None,
            loaders: HashMap::new(),
            inventory_generation: 0,
            chosen: Vec::new(),
            chosen_selection: HashMap::new(),
            _ui_lock: ui_lock,
        };
        model.sync_watchers(&sender);

        let mut widgets = AppWidgets {
            toasts,
            leaflet,
            sidebar_box,
            content_box,
            content_title,
            back_btn,
            nav_top,
            nav_activity,
            job_list,
            job_rows: HashMap::new(),
            stack,
            empty,
            empty_btn,
            sys_banner,
            sys_banner_text,
            tray_bar,
            strip: TaskStrip {
                bar: strip_bar,
                ids: Vec::new(),
                labels: Vec::new(),
                main: None,
            },
            ov: OverviewPage {
                icon: ov_icon,
                headline: ov_headline,
                subline: ov_subline,
                banner: ov_banner,
                list: ov_list,
                rows: HashMap::new(),
                extras: HashMap::new(),
                recent: ov_recent,
                recent_key: String::new(),
            },
            choose,
            act: ActivityPage {
                title: act_title,
                stack: act_stack,
                list: act_list,
            },
            d: Dashboard {
                title,
                paths: paths_label,
                sync_btn,
                sync_reason,
                menu: job_menu,
                banner: job_banner,
                status_icon,
                card_actions,
                card_action,
                headline,
                detail,
                progress,
                f_last,
                f_next,
                f_watch,
                active_grid,
                f_bytes,
                f_speed,
                f_eta,
                transfers_box,
                transfers,
                transfer_rows: Vec::new(),
                recent_box,
                recent,
                recent_key: String::new(),
                history,
                history_key: String::new(),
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
        _root: &Self::Root,
    ) {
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
                        if self.previews.is_previewing(&job.id) {
                            continue;
                        }
                        if let Err(e) = self.start_sync(&job.id, &sender, None) {
                            eprintln!("follow-up run for {}: {e}", job.id);
                        }
                    }
                }
                self.views.retain(|id, _| jobs.iter().any(|j| &j.id == id));
                for a in alerts {
                    self.handle_alert(a, widgets);
                }
            }
            CmdMsg::Startup {
                version,
                reconcile,
                remotes,
            } => {
                self.has_remotes = remotes;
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
                needs_review,
                result,
            } => match result {
                Ok(()) if needs_review => {
                    // The job stays gated. Step 2: choose what syncs from a quick
                    // inventory; the preview starts only when the user asks for it.
                    self.chosen.retain(|c| c != &job_id);
                    self.chosen_selection.remove(&job_id);
                    widgets.choose.discard(&job_id);
                    sender.input(AppMsg::OpenChoose(job_id, true));
                    toast(widgets, "Saved. Choose what syncs, then prepare a preview.");
                }
                Ok(()) => toast(widgets, "Job saved"),
                Err(e) => error_toast(
                    widgets,
                    "The job was saved, but its systemd units could not be set up",
                    &e,
                ),
            },
            CmdMsg::UnitsDone(result) => {
                self.force_poll = true;
                match result {
                    Ok(Some(t)) => toast(widgets, &t),
                    Ok(None) => {}
                    Err((h, b)) => error_toast(widgets, &h, &b),
                }
            }
            CmdMsg::JobRemoved(id, result) => {
                self.deleting.retain(|d| d != &id);
                if result.is_ok() {
                    widgets.choose.discard(&id);
                    self.loaders.remove(&id);
                    self.chosen.retain(|c| c != &id);
                    self.chosen_selection.remove(&id);
                    if self.choosing.as_deref() == Some(id.as_str()) {
                        self.choosing = None;
                    }
                }
                match result {
                    Ok(()) => {
                        self.forget_job(&id);
                        match self.save_config() {
                            Ok(()) => toast(widgets, "Sync folder deleted. No files were deleted."),
                            Err(e) => error_toast(widgets, "Could not save the configuration", &e),
                        }
                    }
                    Err(e) => error_toast(widgets, "Could not delete the job", &e),
                }
            }
            CmdMsg::OpenUrl(Ok(url)) => {
                if let Err(e) = ui::open_uri(&url) {
                    toast(widgets, &e);
                }
            }
            CmdMsg::OpenUrl(Err(e)) => error_toast(widgets, "Could not open the Drive folder", &e),
        }
        self.render(widgets, &sender);
        self.list_dirty = false;
        self.update_tray();
    }
}
