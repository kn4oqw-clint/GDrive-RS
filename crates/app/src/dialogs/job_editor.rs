//! Add/Edit Job window: paths, remote, schedule, watcher, safety and advanced flags.
//! Saving a new job starts the safety wizard (check files + reviewed dry-run resync).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gdrive_sync_core::config::{suggest_job_id, AppConfig, Job, LogLevel};
use gdrive_sync_core::perf::SpeedProfile;
use gdrive_sync_core::remote::{self, RemoteInfo};
use relm4::{adw, gtk};

use crate::app::AppMsg;
use crate::ui;

pub fn open(
    parent: &gtk::Window,
    cfg: &AppConfig,
    existing: Option<Job>,
    tx: relm4::Sender<AppMsg>,
) {
    let is_new = existing.is_none();
    let base = existing.clone().unwrap_or_else(|| Job {
        interval_minutes: cfg.settings.default_interval_minutes,
        debounce_secs: cfg.settings.default_debounce_secs,
        max_delete_percent: cfg.settings.default_max_delete_percent,
        ..Job::default()
    });
    let others: Vec<Job> = cfg
        .jobs
        .iter()
        .filter(|j| Some(&j.id) != existing.as_ref().map(|e| &e.id))
        .cloned()
        .collect();

    let (win, header, content) = ui::dialog_window(
        parent,
        if is_new {
            "Add Sync Job"
        } else {
            "Edit Sync Job"
        },
        640,
        760,
    );
    let cancel = gtk::Button::with_label("Cancel");
    let save = gtk::Button::with_label(if is_new { "Create and Review" } else { "Save" });
    save.add_css_class("suggested-action");
    header.pack_start(&cancel);
    header.pack_end(&save);
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);

    let errors = ui::label("");
    errors.add_css_class("status-error");
    errors.set_visible(false);
    errors.set_margin_start(12);
    errors.set_margin_end(12);
    errors.set_margin_top(12);

    let page = adw::PreferencesPage::new();

    // Identity.
    let g_id = adw::PreferencesGroup::builder().title("Job").build();
    let name_row = adw::EntryRow::builder()
        .title("Display name")
        .text(&base.display_name)
        .build();
    let id_row = adw::EntryRow::builder()
        .title("Job ID (used in systemd unit names)")
        .text(&base.id)
        .build();
    id_row.set_sensitive(is_new);
    g_id.add(&name_row);
    g_id.add(&id_row);
    if is_new {
        // Suggest an ID from the name until the user types their own.
        let last_suggestion = Rc::new(RefCell::new(base.id.clone()));
        let (id_row2, others) = (id_row.clone(), others.clone());
        name_row.connect_changed(move |r| {
            if id_row2.text() == *last_suggestion.borrow() {
                let s = suggest_job_id(&r.text(), &others);
                *last_suggestion.borrow_mut() = s.clone();
                id_row2.set_text(&s);
            }
        });
    }
    page.add(&g_id);

    // Folders.
    let g_paths = adw::PreferencesGroup::builder()
        .title("Folders")
        .description(
            "Use a folder on a local disk, never a mounted cloud drive. Native Google Docs, Sheets and Slides stay in Drive and are not synced. If you change a folder later, you review a preview before it syncs again.",
        )
        .build();
    let local_path = Rc::new(RefCell::new(base.local_path.clone()));
    let local_row = adw::ActionRow::builder()
        .title("Local folder")
        .subtitle(if base.local_path.as_os_str().is_empty() {
            "Not chosen".to_string()
        } else {
            base.local_path.display().to_string()
        })
        .build();
    let choose = gtk::Button::builder()
        .label("Choose...")
        .valign(gtk::Align::Center)
        .build();
    local_row.add_suffix(&choose);
    {
        let win = win.clone();
        let local_path = local_path.clone();
        let local_row = local_row.clone();
        choose.connect_clicked(move |_| {
            let chooser = gtk::FileChooserNative::new(
                Some("Choose the Local Folder to Sync"),
                Some(&win),
                gtk::FileChooserAction::SelectFolder,
                Some("Select"),
                Some("Cancel"),
            );
            let local_path = local_path.clone();
            let local_row = local_row.clone();
            let keep = chooser.clone();
            chooser.connect_response(move |d, resp| {
                if resp == gtk::ResponseType::Accept {
                    if let Some(p) = d.file().and_then(|f| f.path()) {
                        local_row.set_subtitle(&p.display().to_string());
                        *local_path.borrow_mut() = p;
                    }
                }
                let _ = &keep;
            });
            chooser.show();
        });
    }
    g_paths.add(&local_row);

    let remotes: Rc<RefCell<Vec<RemoteInfo>>> = Rc::new(RefCell::new(Vec::new()));
    let remote_model = gtk::StringList::new(&[]);
    let remote_row = adw::ComboRow::builder()
        .title("rclone remote")
        .model(&remote_model)
        .build();
    let refresh = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Reload remotes")
        .build();
    let add_remote = gtk::Button::builder()
        .label("Add Google Drive...")
        .valign(gtk::Align::Center)
        .build();
    remote_row.add_suffix(&refresh);
    remote_row.add_suffix(&add_remote);
    g_paths.add(&remote_row);
    let remote_path_row = adw::EntryRow::builder()
        .title("Folder on the remote (empty = whole drive)")
        .text(&base.remote_path)
        .build();
    g_paths.add(&remote_path_row);
    page.add(&g_paths);

    let load_remotes = {
        let cfg = cfg.clone();
        let remotes = remotes.clone();
        let model = remote_model.clone();
        let row = remote_row.clone();
        let preferred = base.remote.clone();
        move || {
            let cfg = cfg.clone();
            let remotes = remotes.clone();
            let model = model.clone();
            let row = row.clone();
            let preferred = preferred.clone();
            ui::run_blocking(
                move || remote::list_remotes(&cfg),
                move |r| match r {
                    // The list reloads whenever the window regains focus, and opening
                    // the dropdown's popover is itself a focus change. Rebuilding the
                    // model closes the popover, so leave it alone when nothing changed.
                    Ok(list) if !list.is_empty() && *remotes.borrow() == list => {}
                    Ok(list) => {
                        let current = remotes
                            .borrow()
                            .get(row.selected() as usize)
                            .map(|r| r.name.clone());
                        model.splice(0, model.n_items(), &[]);
                        for r in &list {
                            model.append(&format!("{}  ({})", r.name, r.kind));
                        }
                        let want = current.unwrap_or(preferred);
                        let idx = list
                            .iter()
                            .position(|r| r.name == want)
                            .or_else(|| list.iter().position(|r| r.kind == "drive"))
                            .unwrap_or(0);
                        *remotes.borrow_mut() = list;
                        row.set_selected(idx as u32);
                        if remotes.borrow().is_empty() {
                            row.set_subtitle("No remotes yet. Use \"Add Google Drive...\".");
                        } else {
                            row.set_subtitle("");
                        }
                    }
                    Err(e) => row.set_subtitle(&format!("Could not list remotes: {e:#}")),
                },
            );
        }
    };
    load_remotes();
    {
        let load = load_remotes.clone();
        refresh.connect_clicked(move |_| load());
    }
    {
        let win = win.clone();
        let cfg = cfg.clone();
        let tx = tx.clone();
        add_remote.connect_clicked(move |_| {
            super::remote_setup::open(
                win.upcast_ref(),
                &cfg,
                super::remote_setup::Mode::New,
                tx.clone(),
            );
        });
    }
    // Remote list refreshes when this window regains focus (e.g. after adding a remote).
    {
        let load = load_remotes.clone();
        win.connect_is_active_notify(move |w| {
            if w.is_active() {
                load();
            }
        });
    }

    // Triggers.
    let g_sched = adw::PreferencesGroup::builder()
        .title("When to Sync")
        .build();
    let interval = ui::spin(1.0, 10080.0, base.interval_minutes as f64);
    g_sched.add(&ui::row_with(
        "Timer interval (minutes)",
        "A systemd user timer runs the sync this often.",
        &interval,
    ));
    let watch = ui::switch(base.watch_enabled);
    g_sched.add(&ui::row_with(
        "Sync on local file changes",
        "Watches the folder (excluded paths are ignored) while the app runs.",
        &watch,
    ));
    let debounce = ui::spin(1.0, 3600.0, base.debounce_secs as f64);
    g_sched.add(&ui::row_with(
        "Change debounce (seconds)",
        "Waits until the folder has been quiet this long.",
        &debounce,
    ));
    let startup = ui::switch(base.start_on_login);
    g_sched.add(&ui::row_with(
        "Start syncing at login",
        "Enables the timer. With lingering enabled it also runs at boot.",
        &startup,
    ));
    page.add(&g_sched);

    // Safety.
    let g_safe = adw::PreferencesGroup::builder()
        .title("Safety")
        .description("Every run checks that both folders are reachable and limits deletions. These can\u{2019}t be turned off.")
        .build();
    let max_delete = ui::spin(1.0, 100.0, base.max_delete_percent as f64);
    g_safe.add(&ui::row_with(
        "Max delete (percent)",
        "The sync stops if more than this share of files would be deleted on either side.",
        &max_delete,
    ));
    let check_row = adw::EntryRow::builder()
        .title("Access check file name")
        .text(&base.check_filename)
        .build();
    g_safe.add(&check_row);
    page.add(&g_safe);

    // Advanced.
    let g_adv = adw::PreferencesGroup::builder()
        .title("Advanced")
        .description("Additional rclone flags below override the speed settings.")
        .build();
    let speeds = gtk::StringList::new(&SpeedProfile::ALL.map(|p| p.label()));
    let speed_row = adw::ComboRow::builder()
        .title("Transfer speed")
        .model(&speeds)
        .build();
    let speed_index = SpeedProfile::ALL
        .iter()
        .position(|p| *p == base.speed)
        .unwrap_or(0);
    speed_row.set_selected(speed_index as u32);
    speed_row.set_subtitle(SpeedProfile::ALL[speed_index].description());
    speed_row.connect_selected_notify(|row| {
        let i = (row.selected() as usize).min(SpeedProfile::ALL.len() - 1);
        row.set_subtitle(SpeedProfile::ALL[i].description());
    });
    g_adv.add(&speed_row);
    let bw_row = adw::EntryRow::builder()
        .title("Bandwidth limit (--bwlimit, e.g. 10M or 08:00,512k)")
        .text(base.bwlimit.clone().unwrap_or_default())
        .build();
    g_adv.add(&bw_row);
    let levels = gtk::StringList::new(&LogLevel::ALL.map(|l| l.as_str()));
    let level_row = adw::ComboRow::builder()
        .title("rclone log level")
        .model(&levels)
        .build();
    level_row.set_selected(
        LogLevel::ALL
            .iter()
            .position(|l| *l == base.log_level)
            .unwrap_or(1) as u32,
    );
    g_adv.add(&level_row);
    let extra_row = adw::EntryRow::builder()
        .title("Additional rclone flags")
        .text(&base.extra_flags)
        .build();
    g_adv.add(&extra_row);
    page.add(&g_adv);

    let scroll = gtk::ScrolledWindow::builder()
        .child(&page)
        .vexpand(true)
        .build();
    content.append(&errors);
    content.append(&scroll);

    {
        let win = win.clone();
        cancel.connect_clicked(move |_| win.close());
    }
    {
        let win = win.clone();
        save.connect_clicked(move |_| {
            let remote_name = remotes
                .borrow()
                .get(remote_row.selected() as usize)
                .map(|r| r.name.clone())
                .unwrap_or_default();
            let bw = bw_row.text().trim().to_string();
            let job = Job {
                id: id_row.text().trim().to_string(),
                display_name: name_row.text().trim().to_string(),
                remote: remote_name,
                remote_path: remote_path_row.text().trim().trim_matches('/').to_string(),
                local_path: PathBuf::from(&*local_path.borrow()),
                interval_minutes: interval.value_as_int().max(1) as u32,
                watch_enabled: watch.is_active(),
                debounce_secs: debounce.value_as_int().max(1) as u32,
                max_delete_percent: max_delete.value_as_int().clamp(1, 100) as u8,
                check_filename: check_row.text().trim().to_string(),
                bwlimit: (!bw.is_empty()).then_some(bw),
                log_level: LogLevel::ALL
                    [(level_row.selected() as usize).min(LogLevel::ALL.len() - 1)],
                extra_flags: extra_row.text().trim().to_string(),
                speed: SpeedProfile::ALL
                    [(speed_row.selected() as usize).min(SpeedProfile::ALL.len() - 1)],
                start_on_login: startup.is_active(),
                ..base.clone()
            };
            let problems = job.validate(&others);
            if problems.is_empty() {
                // The app sets the job up in the background and, for a new job,
                // prepares the first preview without opening a window.
                win.close();
                tx.emit(AppMsg::JobSaved(Box::new(job), is_new));
            } else {
                errors.set_label(
                    &problems
                        .iter()
                        .map(|p| format!("\u{2022} {p}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                errors.set_visible(true);
            }
        });
    }
    win.present();
}
