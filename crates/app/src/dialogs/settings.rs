//! Global settings: rclone location, defaults, monitoring, notifications, startup,
//! and the lingering helper that lets timers run at boot without a login.

use std::path::{Path, PathBuf};

use adw::prelude::*;
use gdrive_sync_core::config::GlobalSettings;
use gdrive_sync_core::{sysinfo, AppPaths};
use relm4::{adw, gtk};

use crate::app::AppMsg;
use crate::ui;

pub fn open(
    parent: &gtk::Window,
    s: &GlobalSettings,
    paths: &AppPaths,
    _exe: &Path,
    tray_ok: bool,
    tx: relm4::Sender<AppMsg>,
) {
    let (win, header, content) = ui::dialog_window(parent, "Preferences", 640, 780);
    let cancel = gtk::Button::with_label("Cancel");
    let save = gtk::Button::with_label("Save");
    save.add_css_class("suggested-action");
    header.pack_start(&cancel);
    header.pack_end(&save);
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);
    let page = adw::PreferencesPage::new();

    let g_rclone = adw::PreferencesGroup::builder().title("rclone").build();
    let bin_row = adw::EntryRow::builder()
        .title("rclone executable")
        .text(s.rclone_binary.display().to_string())
        .build();
    let conf_row = adw::EntryRow::builder()
        .title("rclone config file (empty = rclone default)")
        .text(
            s.rclone_config
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        )
        .build();
    let pw_row = adw::EntryRow::builder()
        .title("Password command for an encrypted rclone.conf (optional)")
        .text(s.rclone_password_command.clone().unwrap_or_default())
        .build();
    g_rclone.add(&bin_row);
    g_rclone.add(&conf_row);
    g_rclone.add(&pw_row);
    page.add(&g_rclone);

    let g_def = adw::PreferencesGroup::builder()
        .title("Defaults for New Jobs")
        .build();
    let interval = ui::spin(1.0, 10080.0, s.default_interval_minutes as f64);
    let debounce = ui::spin(1.0, 3600.0, s.default_debounce_secs as f64);
    let max_delete = ui::spin(1.0, 100.0, s.default_max_delete_percent as f64);
    g_def.add(&ui::row_with("Timer interval (minutes)", "", &interval));
    g_def.add(&ui::row_with("Change debounce (seconds)", "", &debounce));
    g_def.add(&ui::row_with("Max delete (percent)", "", &max_delete));
    page.add(&g_def);

    let g_mon = adw::PreferencesGroup::builder()
        .title("Monitoring")
        .description("Each job's rclone gets a loopback-only remote-control port (127.0.0.1) for live transfer stats. Only read-only statistics are queried; configuration endpoints stay locked.")
        .build();
    let rc = ui::switch(s.rc_enabled);
    let port = ui::spin(1024.0, 65000.0, s.rc_base_port as f64);
    let active = ui::spin(500.0, 10000.0, s.poll_active_ms as f64);
    let idle = ui::spin(1000.0, 60000.0, s.poll_idle_ms as f64);
    let stall = ui::spin(1.0, 1440.0, s.stall_timeout_minutes as f64);
    let threshold = ui::spin(1.0, 50.0, s.failure_notify_threshold as f64);
    g_mon.add(&ui::row_with(
        "Live transfer statistics (rclone RC)",
        "",
        &rc,
    ));
    g_mon.add(&ui::row_with(
        "RC base port",
        "Job N listens on base + N.",
        &port,
    ));
    g_mon.add(&ui::row_with(
        "Poll interval while syncing (ms)",
        "",
        &active,
    ));
    g_mon.add(&ui::row_with("Poll interval while idle (ms)", "", &idle));
    g_mon.add(&ui::row_with(
        "Report a stall after (minutes without progress)",
        "",
        &stall,
    ));
    g_mon.add(&ui::row_with(
        "Notify after this many failed runs in a row",
        "",
        &threshold,
    ));
    page.add(&g_mon);

    let g_notify = adw::PreferencesGroup::builder()
        .title("Notifications")
        .build();
    let n_fail = ui::switch(s.notify_failures);
    let n_auth = ui::switch(s.notify_auth_problems);
    let n_large = ui::switch(s.notify_large_sync);
    let large = ui::spin(1.0, 100000.0, s.large_sync_threshold_files as f64);
    g_notify.add(&ui::row_with("Failures, stops and stalls", "", &n_fail));
    g_notify.add(&ui::row_with("Expired Google authorization", "", &n_auth));
    g_notify.add(&ui::row_with("Large syncs", "", &n_large));
    g_notify.add(&ui::row_with("Large sync threshold (files)", "", &large));
    page.add(&g_notify);

    let g_start = adw::PreferencesGroup::builder()
        .title("Startup and Background")
        .build();
    let autostart = ui::switch(sysinfo::autostart_enabled(paths));
    g_start.add(&ui::row_with(
        "Start the app at login (in the tray)",
        "Needed for file-change detection. Timers run without the app.",
        &autostart,
    ));
    let close_tray = ui::switch(s.close_to_tray);
    close_tray.set_sensitive(tray_ok);
    g_start.add(&ui::row_with(
        "Closing the window keeps running in the tray",
        if tray_ok {
            ""
        } else {
            "No tray is available on this desktop."
        },
        &close_tray,
    ));
    let linger_btn = gtk::Button::builder().valign(gtk::Align::Center).build();
    let linger_row = adw::ActionRow::builder()
        .title("Run timers at boot without logging in (lingering)")
        .build();
    linger_row.add_suffix(&linger_btn);
    let update_linger = {
        let (row, btn) = (linger_row.clone(), linger_btn.clone());
        move || match sysinfo::linger_enabled() {
            Some(true) => {
                row.set_subtitle("Enabled: your sync timers start at boot.");
                btn.set_label("Enabled");
                btn.set_sensitive(false);
            }
            Some(false) => {
                row.set_subtitle(&format!(
                    "Disabled: timers only run while you are logged in. Enable here, or run: loginctl enable-linger {}",
                    sysinfo::current_user()
                ));
                btn.set_label("Enable");
                btn.set_sensitive(true);
            }
            None => {
                row.set_subtitle("Could not query loginctl.");
                btn.set_sensitive(false);
            }
        }
    };
    update_linger();
    {
        let win = win.clone();
        linger_btn.connect_clicked(move |_| {
            if let Err(e) = sysinfo::enable_linger() {
                ui::error_dialog(&win, "Could not enable lingering", &format!("{e:#}"));
            }
            update_linger();
        });
    }
    g_start.add(&linger_row);
    if let Some(n) = sysinfo::inotify_max_user_watches() {
        g_start.add(&adw::ActionRow::builder()
            .title("inotify watch limit")
            .subtitle(format!("{n} folders can be watched in total (fs.inotify.max_user_watches). Excluded folders do not count."))
            .build());
    }
    page.add(&g_start);

    let scroll = gtk::ScrolledWindow::builder()
        .child(&page)
        .vexpand(true)
        .build();
    content.append(&scroll);

    {
        let win = win.clone();
        cancel.connect_clicked(move |_| win.close());
    }
    {
        let win = win.clone();
        let base = s.clone();
        save.connect_clicked(move |_| {
            let text_opt = |t: String| {
                let t = t.trim().to_string();
                (!t.is_empty()).then_some(t)
            };
            let new = GlobalSettings {
                rclone_binary: PathBuf::from(bin_row.text().trim()),
                rclone_config: text_opt(conf_row.text().to_string()).map(PathBuf::from),
                rclone_password_command: text_opt(pw_row.text().to_string()),
                default_interval_minutes: interval.value_as_int() as u32,
                default_debounce_secs: debounce.value_as_int() as u32,
                default_max_delete_percent: max_delete.value_as_int() as u8,
                rc_enabled: rc.is_active(),
                rc_base_port: port.value_as_int() as u16,
                poll_active_ms: active.value_as_int() as u64,
                poll_idle_ms: idle.value_as_int() as u64,
                stall_timeout_minutes: stall.value_as_int() as u32,
                failure_notify_threshold: threshold.value_as_int() as u32,
                notify_failures: n_fail.is_active(),
                notify_auth_problems: n_auth.is_active(),
                notify_large_sync: n_large.is_active(),
                large_sync_threshold_files: large.value_as_int() as u32,
                close_to_tray: close_tray.is_active(),
                ..base.clone()
            };
            if !new.rclone_binary.is_absolute() {
                ui::error_dialog(
                    &win,
                    "Invalid rclone path",
                    "The rclone executable must be an absolute path.",
                );
                return;
            }
            tx.emit(AppMsg::SettingsSaved(Box::new(new), autostart.is_active()));
            win.close();
        });
    }
    win.present();
}
