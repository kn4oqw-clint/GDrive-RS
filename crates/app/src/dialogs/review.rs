//! Preview review window. It only renders a preview that the app's PreviewManager
//! owns: closing the window hides it and the preview keeps running; "Cancel preview"
//! is the only way to stop it. The real run is offered only for a finished preview
//! whose job inputs have not changed since it started.
//!
//! The window never shows rclone output. The full output is in the job log (View Log).

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gdrive_sync_core::rclone::RunKind;
use gdrive_sync_core::runlog::PlannedAction;
use relm4::{adw, gtk};

use crate::app::AppMsg;
use crate::preview::{PreviewTask, TaskState};
use crate::ui;

fn intro(kind: RunKind, first: bool) -> &'static str {
    match kind {
        RunKind::ResyncDryRun if first => {
            "The first sync copies files that are on only one side to the other and deletes nothing. If a file differs, the newer copy wins and the older local copy is kept in a backup folder."
        }
        RunKind::ResyncDryRun => {
            "This re-syncs both sides and deletes nothing. If a file differs, the newer copy wins and the older local copy is kept in a backup folder."
        }
        RunKind::ForceDryRun => {
            "This preview skips the deletion safety limit. Check every deletion below and only continue if these deletions are intended. Nothing has been changed yet."
        }
        _ => "This preview shows what the next sync would do. Nothing has been changed yet.",
    }
}

fn confirm_label(kind: RunKind, first: bool) -> &'static str {
    match kind {
        RunKind::ResyncDryRun if first => "Start First Sync",
        RunKind::ResyncDryRun => "Re-sync Both Sides",
        RunKind::ForceDryRun => "Sync and Delete",
        _ => "Sync Now",
    }
}

/// Most file rows the list builds; the rest are counted, and listed in View Log.
const MAX_ROWS: usize = 2000;

pub struct ReviewWindow {
    pub win: adw::Window,
    title: adw::WindowTitle,
    intro: gtk::Label,
    risk_box: gtk::Box,
    risk: gtk::Label,
    spinner: gtk::Spinner,
    status: gtk::Label,
    summary: gtk::Label,
    files: gtk::Expander,
    plan: gtk::ListBox,
    confirm: gtk::Button,
    cancel_preview: gtk::Button,
    rerun: gtk::Button,
    /// Starts the reviewed run that resolves a failed plain preview.
    follow_up: gtk::Button,
    follow_kind: Rc<Cell<Option<RunKind>>>,
    view_log: gtk::Button,
    /// Generation shown in the file list, so it is built once per result.
    filled: Cell<u64>,
    /// Generation the confirm button refers to.
    generation: Rc<Cell<u64>>,
}

impl ReviewWindow {
    pub fn new(parent: &gtk::Window, job_id: &str, tx: relm4::Sender<AppMsg>) -> Self {
        // Not modal: the main window stays usable while a preview runs.
        let win = adw::Window::builder()
            .transient_for(parent)
            .modal(false)
            .default_width(760)
            .default_height(480)
            .hide_on_close(true)
            .build();
        let (header, content) = ui::set_page(&win, "Preview");
        let title = adw::WindowTitle::new("Preview", "");
        header.set_title_widget(Some(&title));
        let close = gtk::Button::with_label("Close");
        close.set_tooltip_text(Some("Hide this window. The preview keeps running."));
        header.pack_start(&close);
        header.set_show_end_title_buttons(false);
        let confirm = gtk::Button::with_label("Sync Now");
        confirm.add_css_class("suggested-action");
        confirm.set_sensitive(false);
        header.pack_end(&confirm);

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_start(24)
            .margin_end(24)
            .margin_top(24)
            .margin_bottom(24)
            .build();
        let risk = ui::label("");
        risk.add_css_class("heading");
        let risk_icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
        risk_icon.set_valign(gtk::Align::Start);
        let risk_box = gtk::Box::builder().spacing(12).build();
        risk_box.add_css_class("alert-box");
        risk_box.add_css_class("error");
        risk_box.append(&risk_icon);
        risk_box.append(&risk);
        risk_box.set_visible(false);
        body.append(&risk_box);

        let intro = ui::label("");
        intro.add_css_class("dim-label");
        body.append(&intro);

        let spinner = gtk::Spinner::new();
        let status = ui::label("");
        status.set_hexpand(true);
        let status_box = gtk::Box::builder().spacing(12).build();
        status_box.append(&spinner);
        status_box.append(&status);
        body.append(&status_box);

        let summary = ui::label("");
        summary.add_css_class("title-4");
        summary.set_visible(false);
        body.append(&summary);

        let plan = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .build();
        plan.add_css_class("boxed-list");
        let plan_scroll = gtk::ScrolledWindow::builder()
            .child(&plan)
            .propagate_natural_height(true)
            .max_content_height(360)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let files = gtk::Expander::builder()
            .label("Show files")
            .child(&plan_scroll)
            .visible(false)
            .build();
        body.append(&files);

        let cancel_preview = gtk::Button::with_label("Cancel Preview");
        cancel_preview.add_css_class("destructive-action");
        let rerun = gtk::Button::with_label("Run a Fresh Preview");
        let follow_up = gtk::Button::new();
        follow_up.set_visible(false);
        let view_log = gtk::Button::with_label("View Log");
        view_log.add_css_class("flat");
        let actions = gtk::Box::builder().spacing(8).build();
        actions.append(&cancel_preview);
        actions.append(&follow_up);
        actions.append(&rerun);
        actions.append(&view_log);
        body.append(&actions);

        let scroll = gtk::ScrolledWindow::builder()
            .child(&body)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        content.append(&scroll);

        let generation = Rc::new(Cell::new(0));
        {
            let win = win.clone();
            close.connect_clicked(move |_| win.set_visible(false));
        }
        // Escape hides too; like Close, it never cancels the preview.
        let keys = gtk::ShortcutController::new();
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("Escape"),
            Some(gtk::CallbackAction::new(|w, _| {
                w.set_visible(false);
                gtk::glib::Propagation::Stop
            })),
        ));
        win.add_controller(keys);
        let id = job_id.to_string();
        {
            let (tx, id, generation) = (tx.clone(), id.clone(), generation.clone());
            confirm.connect_clicked(move |_| {
                tx.emit(AppMsg::ReviewConfirmed(id.clone(), generation.get()));
            });
        }
        {
            let (tx, id) = (tx.clone(), id.clone());
            cancel_preview.connect_clicked(move |_| tx.emit(AppMsg::CancelPreview(id.clone())));
        }
        {
            let (tx, id) = (tx.clone(), id.clone());
            rerun.connect_clicked(move |_| tx.emit(AppMsg::RerunPreview(id.clone())));
        }
        let follow_kind: Rc<Cell<Option<RunKind>>> = Rc::new(Cell::new(None));
        {
            let (tx, id, follow_kind) = (tx.clone(), id.clone(), follow_kind.clone());
            follow_up.connect_clicked(move |_| {
                if let Some(kind) = follow_kind.get() {
                    tx.emit(AppMsg::StartReview(id.clone(), kind));
                }
            });
        }
        {
            let (tx, id) = (tx, id);
            view_log.connect_clicked(move |_| tx.emit(AppMsg::ViewLogFor(id.clone())));
        }

        ReviewWindow {
            win,
            title,
            intro,
            risk_box,
            risk,
            spinner,
            status,
            summary,
            files,
            plan,
            confirm,
            cancel_preview,
            rerun,
            follow_up,
            follow_kind,
            view_log,
            filled: Cell::new(0),
            generation,
        }
    }

    /// Show the job's preview task. `task` is None after it was cancelled or confirmed.
    /// first: the job has never synced, so its re-sync is called the first sync.
    pub fn update(&self, job_label: &str, task: Option<&PreviewTask>, stale: bool, first: bool) {
        self.follow_up.set_visible(false);
        self.follow_kind.set(None);
        let Some(task) = task else {
            self.title.set_title(job_label);
            self.title.set_subtitle("No preview");
            self.spinner.stop();
            self.status
                .set_label("There is no preview for this folder right now.");
            self.summary.set_visible(false);
            self.files.set_visible(false);
            self.risk_box.set_visible(false);
            self.confirm.set_sensitive(false);
            self.cancel_preview.set_visible(false);
            self.rerun.set_visible(true);
            self.view_log.set_visible(false);
            return;
        };
        self.generation.set(task.generation);
        self.title.set_title(job_label);
        self.title.set_subtitle(match task.kind {
            RunKind::ResyncDryRun if first => "Review first sync",
            RunKind::ResyncDryRun => "Review re-sync",
            RunKind::ForceDryRun => "Review deletions",
            _ => "Preview changes",
        });
        self.win.set_title(Some(&format!("Preview: {job_label}")));
        self.intro.set_label(intro(task.kind, first));
        self.confirm.set_label(confirm_label(task.kind, first));
        for c in ["suggested-action", "destructive-action"] {
            self.confirm.remove_css_class(c);
        }
        self.confirm
            .add_css_class(if task.kind == RunKind::ForceDryRun {
                "destructive-action"
            } else {
                "suggested-action"
            });

        let active = task.is_active();
        self.cancel_preview.set_visible(active);
        self.spinner.set_visible(active);
        self.spinner.set_spinning(active);
        self.status.remove_css_class("status-error");
        match &task.state {
            TaskState::Running(_) | TaskState::WaitingForLock { .. } => {
                self.status.set_label(&format!(
                    "{}. You can close this window; the preview keeps running.",
                    task.progress_text()
                ));
                self.summary.set_visible(false);
                self.files.set_visible(false);
                self.risk_box.set_visible(false);
                self.rerun.set_visible(false);
                self.view_log.set_visible(false);
                self.confirm.set_sensitive(false);
            }
            TaskState::Failed {
                message,
                offline,
                follow_up,
            } => {
                // A plain preview that tripped a safety check offers the reviewed
                // run that resolves it, in this window.
                if let Some(reason) = follow_up {
                    let kind = reason.recovery_kind();
                    self.follow_kind.set(Some(kind));
                    self.follow_up.set_label(reason.action_label());
                    for c in ["suggested-action", "destructive-action"] {
                        self.follow_up.remove_css_class(c);
                    }
                    self.follow_up
                        .add_css_class(if kind == RunKind::ForceDryRun {
                            "destructive-action"
                        } else {
                            "suggested-action"
                        });
                    self.follow_up.set_visible(true);
                }
                self.status.set_label(message);
                self.status.add_css_class("status-error");
                self.summary.set_visible(false);
                self.files.set_visible(false);
                self.risk_box.set_visible(false);
                self.rerun.set_label(if *offline {
                    "Retry"
                } else {
                    "Run a Fresh Preview"
                });
                self.rerun.set_visible(true);
                self.view_log.set_visible(true);
                self.confirm.set_sensitive(false);
            }
            TaskState::Ready(result) => {
                let s = &result.summary;
                if stale {
                    self.status.set_label("The folder or exclusion rules changed after this preview started, so it can't be used. Run a fresh preview.");
                    self.status.add_css_class("status-error");
                } else {
                    self.status
                        .set_label("Preview finished. Nothing has been changed yet.");
                }
                self.risk.set_label(&s.risk().unwrap_or_default());
                self.risk_box.set_visible(s.risk().is_some());
                self.summary.set_label(&s.sentence());
                self.summary.set_visible(true);
                self.files.set_visible(!result.changes.is_empty());
                self.rerun.set_label("Run a Fresh Preview");
                self.rerun.set_visible(stale);
                self.view_log.set_visible(false);
                self.confirm.set_sensitive(!stale);
                if self.filled.get() != task.generation {
                    self.filled.set(task.generation);
                    self.files.set_expanded(false);
                    ui::clear_list(&self.plan);
                    for c in result.changes.iter().take(MAX_ROWS) {
                        let row = adw::ActionRow::builder()
                            .title(gtk::glib::markup_escape_text(&c.path).as_str())
                            .subtitle(match c.action {
                                PlannedAction::CopyToRemote => "Will upload to Google Drive",
                                PlannedAction::CopyToLocal => "Will download from Google Drive",
                                PlannedAction::DeleteRemote => "Will be deleted from Google Drive",
                                PlannedAction::DeleteLocal => "Will be deleted from this computer",
                            })
                            .build();
                        row.add_prefix(&gtk::Image::from_icon_name(match c.action {
                            PlannedAction::CopyToRemote => "go-up-symbolic",
                            PlannedAction::CopyToLocal => "go-down-symbolic",
                            PlannedAction::DeleteRemote | PlannedAction::DeleteLocal => {
                                "user-trash-symbolic"
                            }
                        }));
                        if c.action.is_delete() {
                            row.add_css_class("delete-line");
                        }
                        self.plan.append(&row);
                    }
                    if result.changes.len() > MAX_ROWS {
                        let more = ui::dim_label(&format!(
                            "{} more files are listed in View Log.",
                            result.changes.len() - MAX_ROWS
                        ));
                        more.set_margin_top(8);
                        more.set_margin_bottom(8);
                        more.set_margin_start(12);
                        self.plan.append(&more);
                    }
                }
            }
        }
    }
}
