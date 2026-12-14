//! About window with the rclone version check and environment diagnostics.

use adw::prelude::*;
use gdrive_sync_core::config::AppConfig;
use gdrive_sync_core::{sysinfo, AppPaths, APP_ID};
use relm4::{adw, gtk};

pub fn open(
    parent: &gtk::Window,
    cfg: &AppConfig,
    rclone_version: Option<&str>,
    tray_ok: bool,
    paths: &AppPaths,
) {
    let rclone =
        rclone_version.unwrap_or("rclone not found or too old (see the banner in the main window)");
    let tray = if tray_ok {
        "System tray: available".to_string()
    } else if sysinfo::is_gnome() {
        "System tray: not available. GNOME needs the AppIndicator extension (gnome-shell-extension-appindicator).".to_string()
    } else {
        "System tray: not available on this desktop.".to_string()
    };
    let linger = match sysinfo::linger_enabled() {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unknown",
    };
    let debug = format!(
        "{rclone}\nrclone binary: {}\n{tray}\nLingering: {linger}\nConfig: {}\nState and logs: {}\nUnits: {}\nJobs: {}",
        cfg.settings.rclone_binary.display(),
        paths.config_file.display(),
        paths.state_dir.display(),
        paths.unit_dir.display(),
        cfg.jobs.len(),
    );
    let about = adw::AboutWindow::builder()
        .transient_for(parent)
        .modal(true)
        .application_name("rclone Google Drive Sync")
        .application_icon(APP_ID)
        .version(env!("CARGO_PKG_VERSION"))
        .comments(format!(
            "Two-way Google Drive sync with rclone bisync, systemd user timers and per-file exclusions.\n\n{rclone}"
        ))
        .developer_name("Clint Chance")
        .license_type(gtk::License::MitX11)
        .debug_info(debug)
        .build();
    about.present();
}
