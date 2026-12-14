//! Dry-run review: previews a bisync (plain, `--resync` or `--force`), summarizes the
//! planned changes, and only then offers the real run. This is the safety gate for
//! initial setup, re-baselines and forced runs.
//!
//! A re-baseline preview runs three steps in order: make sure the check files exist,
//! list files that are newer on the remote (the real resync downloads those first,
//! backing up the older local copies), then preview the resync itself.
//!
//! The review can take over an existing window (`show_in`), so adding a job or saving
//! exclusions continues in the same window instead of opening another one.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gdrive_sync_core::config::{AppConfig, Job, LogLevel};
use gdrive_sync_core::hooks::{self, ExitInfo};
use gdrive_sync_core::rclone::{
    locked_bisync_argv, newer_from_remote_argv, spawn_streaming, ArgOptions, ProcessHandle, RunKind,
};
use gdrive_sync_core::remote;
use gdrive_sync_core::runlog::{
    analyze_run, dry_run_copies, merge_resync_plan, planned_changes, PlannedAction, PlannedChange,
};
use gdrive_sync_core::state::BlockReason;
use gdrive_sync_core::{AppPaths, LOCKED_EXIT_CODE};
use relm4::{adw, gtk};

use crate::app::AppMsg;
use crate::ui;

enum Event {
    Line(String),
    Exit(Option<i32>),
}

fn intro(kind: RunKind) -> &'static str {
    match kind {
        RunKind::ResyncDryRun => {
            "A re-baseline makes both sides match without deleting anything. Files that exist on only one side are copied to the other. Where a file differs, the newer copy wins: files that are newer on Google Drive are downloaded first (the older local copy is moved to a backup folder), then your local files are uploaded. Native Google Docs, Sheets and Slides stay in Drive and are not synced. Nothing has been changed yet."
        }
        RunKind::ForceDryRun => {
            "This preview runs with --force, which bypasses the max-delete safety limit. Check every deletion below. Only confirm if these deletions are intended."
        }
        _ => "This preview shows what the next sync would do. Nothing is changed.",
    }
}

fn confirm_label(kind: RunKind) -> &'static str {
    match kind {
        RunKind::ResyncDryRun => "Run Re-baseline",
        RunKind::ForceDryRun => "Force Sync",
        _ => "Sync Now",
    }
}

const REVIEW_WIDTH: i32 = 900;
/// Tallest the planned-changes list and the rclone output get before they scroll,
/// which keeps the whole window within a 1080p screen.
const PLAN_MAX_HEIGHT: i32 = 360;
const OUTPUT_MAX_HEIGHT: i32 = 260;

/// Resize the window to its content's natural height (GTK 4 applies a changed
/// default size to a visible window; -1 means "natural").
fn fit(win: &adw::Window) {
    win.set_default_size(REVIEW_WIDTH, -1);
}

/// Open the review in a new window and return it.
pub fn open(
    parent: &gtk::Window,
    cfg: &AppConfig,
    paths: &AppPaths,
    job: Job,
    kind: RunKind,
    tx: relm4::Sender<AppMsg>,
) -> adw::Window {
    // Height follows the content (see `fit`), so no default height.
    let win = adw::Window::builder()
        .transient_for(parent)
        .modal(true)
        .default_width(REVIEW_WIDTH)
        .build();
    show_in(&win, cfg, paths, job, kind, tx);
    win.present();
    win
}

/// Turn an existing window into the review.
pub fn show_in(
    win: &adw::Window,
    cfg: &AppConfig,
    paths: &AppPaths,
    job: Job,
    kind: RunKind,
    tx: relm4::Sender<AppMsg>,
) {
    let (header, content) =
        ui::set_page(win, &format!("{}: {}", kind.label(), job.display_label()));
    let close = gtk::Button::with_label("Cancel");
    header.pack_start(&close);
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);
    let confirm = gtk::Button::with_label(confirm_label(kind));
    confirm.add_css_class(if kind == RunKind::ForceDryRun {
        "destructive-action"
    } else {
        "suggested-action"
    });
    confirm.set_sensitive(false);
    header.pack_end(&confirm);

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_start(18)
        .margin_end(18)
        .margin_top(18)
        .margin_bottom(18)
        .build();
    body.append(&ui::label(intro(kind)));
    let status_box = gtk::Box::builder().spacing(8).build();
    let spinner = gtk::Spinner::builder().spinning(true).build();
    let status = ui::label("Starting...");
    status_box.append(&spinner);
    status_box.append(&status);
    body.append(&status_box);
    let summary = ui::label("");
    summary.add_css_class("heading");
    summary.set_visible(false);
    body.append(&summary);
    let plan = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    plan.add_css_class("boxed-list");
    // Both panes take their content's height up to a cap, then scroll, so the
    // window can shrink and grow with them (see `fit`).
    let plan_scroll = gtk::ScrolledWindow::builder()
        .child(&plan)
        .propagate_natural_height(true)
        .max_content_height(PLAN_MAX_HEIGHT)
        .build();
    plan_scroll.set_visible(false);
    body.append(&plan_scroll);
    let (out_scroll, out_view) = ui::text_view(120);
    out_scroll.set_vexpand(false);
    out_scroll.set_propagate_natural_height(true);
    out_scroll.set_max_content_height(OUTPUT_MAX_HEIGHT);
    ui::ensure_tags(&out_view.buffer());
    let out_exp = gtk::Expander::builder()
        .label("rclone output")
        .child(&out_scroll)
        .build();
    {
        // Shrink when the output is hidden, grow when it is shown.
        let win = win.clone();
        out_exp.connect_expanded_notify(move |_| fit(&win));
    }
    body.append(&out_exp);
    content.append(&body);
    // A reused editor or exclusions window takes the review's size.
    fit(win);

    // Closing or cancelling stops whatever rclone process is running and the
    // remaining steps.
    let handle: Rc<RefCell<Option<ProcessHandle>>> = Rc::new(RefCell::new(None));
    let cancelled = Rc::new(Cell::new(false));
    let stop = {
        let (handle, cancelled) = (handle.clone(), cancelled.clone());
        move || {
            cancelled.set(true);
            if let Some(h) = handle.borrow().as_ref() {
                h.cancel();
            }
        }
    };
    {
        let (stop, win) = (stop.clone(), win.clone());
        close.connect_clicked(move |_| {
            stop();
            win.close();
        });
    }
    win.connect_close_request(move |_| {
        stop();
        gtk::glib::Propagation::Proceed
    });
    // Kept for offering a follow-up review in this window (see `preview_follow_up`).
    let follow_tx = tx.clone();
    {
        let (win, job_id) = (win.clone(), job.id.clone());
        confirm.connect_clicked(move |_| {
            tx.emit(AppMsg::ReviewConfirmed(
                job_id.clone(),
                kind.real_counterpart(),
            ));
            win.close();
        });
    }

    let (cfg, paths, win) = (cfg.clone(), paths.clone(), win.clone());
    gtk::glib::spawn_future_local(async move {
        let fail = |text: String| {
            spinner.stop();
            status.set_label(&text);
            status.add_css_class("status-error");
            close.set_label("Close");
            fit(&win);
        };
        let mut all_lines: Vec<String> = Vec::new();
        let mut newer_on_remote: Vec<String> = Vec::new();

        if kind == RunKind::ResyncDryRun {
            status.set_label(&format!(
                "Making sure the \"{}\" check file exists on both sides...",
                job.check_filename
            ));
            let (c, j) = (cfg.clone(), job.clone());
            match gtk::gio::spawn_blocking(move || remote::ensure_check_files(&c, &j)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return fail(format!("Could not create the check files: {e:#}")),
                Err(_) => return fail("Creating the check files crashed.".into()),
            }
            if cancelled.get() {
                return;
            }
            status.set_label("Looking for files that are newer on Google Drive...");
            let argv =
                newer_from_remote_argv(&cfg, &job, &paths, true, None, std::path::Path::new("/"));
            let (lines, code) = match run_streamed(argv, &out_view, &handle).await {
                Ok(r) => r,
                Err(e) => return fail(e),
            };
            if cancelled.get() {
                return;
            }
            if code != Some(0) {
                return fail(failure_text(&lines, code));
            }
            newer_on_remote = dry_run_copies(&lines.join("\n"));
            all_lines.extend(lines);
        }

        status.set_label("Comparing both sides (this lists every file and can take a while for large folders)...");
        let mut argv = match locked_bisync_argv(&cfg, &job, &paths, kind, &ArgOptions::default()) {
            Ok(a) => a,
            Err(e) => return fail(format!("Cannot build the command: {e:#}")),
        };
        // The planned changes are logged at INFO; make sure they are visible.
        if matches!(job.log_level, LogLevel::Notice | LogLevel::Error) {
            argv.push("--log-level=INFO".into());
        }
        let (lines, code) = match run_streamed(argv, &out_view, &handle).await {
            Ok(r) => r,
            Err(e) => return fail(e),
        };
        all_lines.extend(lines.iter().cloned());

        // Record the preview in the job log and history.
        let exit = code
            .map(ExitInfo::Exited)
            .unwrap_or(ExitInfo::Signaled("TERM".into()));
        let (p, id, recorded) = (paths.clone(), job.id.clone(), all_lines.clone());
        ui::run_blocking(
            move || hooks::record_app_run(&p, &id, kind, &recorded, exit),
            |r| {
                if let Err(e) = r {
                    eprintln!("recording dry run: {e:#}");
                }
            },
        );
        if cancelled.get() {
            return;
        }
        if code != Some(0) {
            let text = failure_text(&lines, code);
            let follow_up =
                analyze_run(&lines.iter().map(String::as_str).collect::<Vec<_>>(), code)
                    .issue
                    .filter(|_| code != Some(LOCKED_EXIT_CODE))
                    .and_then(|issue| BlockReason::preview_follow_up(kind, &issue));
            let Some((reason, next)) = follow_up else {
                return fail(text);
            };
            // Offer the reviewed run that resolves the failure, so the user does not
            // have to wait for a scheduled run to block the job first.
            fail(format!("{text}\n\n{}", reason.advice()));
            let next_btn = gtk::Button::with_label(reason.action_label());
            next_btn.add_css_class(if next == RunKind::ForceDryRun {
                "destructive-action"
            } else {
                "suggested-action"
            });
            header.pack_end(&next_btn);
            confirm.set_visible(false);
            let (win, cfg, paths, job, tx) = (
                win.clone(),
                cfg.clone(),
                paths.clone(),
                job.clone(),
                follow_tx.clone(),
            );
            next_btn.connect_clicked(move |_| {
                show_in(&win, &cfg, &paths, job.clone(), next, tx.clone());
            });
            return;
        }

        let mut changes = planned_changes(&lines.join("\n"));
        if kind == RunKind::ResyncDryRun {
            changes = merge_resync_plan(&newer_on_remote, changes);
        }
        spinner.stop();
        status.set_label("Preview finished. Nothing has been changed yet.");
        show_plan(&changes, &summary, &plan, &plan_scroll);
        confirm.set_sensitive(true);
        fit(&win);
    });
}

/// Run one rclone command, streaming its output into the text view.
async fn run_streamed(
    argv: Vec<String>,
    out_view: &gtk::TextView,
    handle: &Rc<RefCell<Option<ProcessHandle>>>,
) -> Result<(Vec<String>, Option<i32>), String> {
    let (etx, erx) = async_channel::unbounded::<Event>();
    let etx2 = etx.clone();
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    let h = spawn_streaming(
        cmd,
        move |l| {
            let _ = etx.send_blocking(Event::Line(l));
        },
        move |c| {
            let _ = etx2.send_blocking(Event::Exit(c));
        },
    )
    .map_err(|e| format!("Could not start rclone: {e:#}"))?;
    *handle.borrow_mut() = Some(h);
    let buffer = out_view.buffer();
    let mut lines = Vec::new();
    let mut code = None;
    while let Ok(ev) = erx.recv().await {
        match ev {
            Event::Line(l) => {
                ui::append_log_line(&buffer, &l);
                if lines.len() % 50 == 0 {
                    ui::scroll_to_end(out_view);
                }
                lines.push(l);
            }
            Event::Exit(c) => {
                code = c;
                break;
            }
        }
    }
    ui::scroll_to_end(out_view);
    handle.borrow_mut().take();
    Ok((lines, code))
}

fn failure_text(lines: &[String], code: Option<i32>) -> String {
    if code == Some(LOCKED_EXIT_CODE) {
        return "Another run of this job is in progress. Try again when it has finished.".into();
    }
    let analysis = analyze_run(&lines.iter().map(String::as_str).collect::<Vec<_>>(), code);
    let reason = analysis
        .issue
        .map(|i| format!("{}: {}", i.title(), i.message()))
        .unwrap_or_else(|| "rclone reported an error.".into());
    format!("The preview failed, so the real run is not offered.\n{reason}")
}

fn show_plan(
    changes: &[PlannedChange],
    summary: &gtk::Label,
    plan: &gtk::ListBox,
    plan_scroll: &gtk::ScrolledWindow,
) {
    let count = |a: PlannedAction| changes.iter().filter(|c| c.action == a).count();
    let deletes = count(PlannedAction::DeleteLocal) + count(PlannedAction::DeleteRemote);
    let described: Vec<String> = PlannedAction::ALL
        .iter()
        .map(|a| (*a, count(*a)))
        .filter(|(_, n)| *n > 0)
        .map(|(a, n)| a.count_phrase(n))
        .collect();
    summary.set_label(&if described.is_empty() {
        "No changes needed: both sides already match.".to_string()
    } else {
        format!("Planned: {}.", described.join(", "))
    });
    if deletes > 0 {
        summary.add_css_class("status-error");
    }
    summary.set_visible(true);
    for c in changes.iter().take(2000) {
        let row = adw::ActionRow::builder()
            .title(gtk::glib::markup_escape_text(&c.path).as_str())
            .subtitle(c.action.label())
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(match c.action {
            PlannedAction::CopyToRemote => "go-up-symbolic",
            PlannedAction::CopyToLocal => "go-down-symbolic",
            PlannedAction::DeleteRemote | PlannedAction::DeleteLocal => "user-trash-symbolic",
        }));
        if c.action.is_delete() {
            row.add_css_class("delete-line");
        }
        plan.append(&row);
    }
    if changes.len() > 2000 {
        plan.append(&ui::dim_label(&format!(
            "...and {} more (see the rclone output).",
            changes.len() - 2000
        )));
    }
    plan_scroll.set_visible(!changes.is_empty());
}
