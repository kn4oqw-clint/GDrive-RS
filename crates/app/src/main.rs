//! rclone-gdrive-manager: GTK4 front end plus the `hook` subcommands that the
//! generated systemd units call. Hooks never touch GTK, so they work headless.

mod app;
mod choose;
mod dialogs;
mod inventory;
mod notify;
mod poll;
mod preview;
mod tray;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use gdrive_sync_core::hooks::{self, ExitInfo};
use gdrive_sync_core::rclone::RunKind;
use gdrive_sync_core::state::{is_locked, BlockReason, Outcome};
use gdrive_sync_core::{AppConfig, AppPaths};

const USAGE: &str = "\
Usage:
  rclone-gdrive-manager [--hidden]       Start the app (--hidden: start in the tray)
  rclone-gdrive-manager hook pre-run  <job> <kind>
  rclone-gdrive-manager hook post-run <job> <kind>
  rclone-gdrive-manager hook run      <job> <kind>
  rclone-gdrive-manager --version";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("hook") => run_hook(&args[1..]),
        Some("--version") => {
            println!("rclone-gdrive-manager {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help") | Some("-h") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("--hidden") | None => {
            app::run(args.iter().any(|a| a == "--hidden"));
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument {other}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run_hook(args: &[String]) -> ExitCode {
    let (Some(phase), Some(job), Some(kind)) = (
        args.first(),
        args.get(1),
        args.get(2).and_then(|k| RunKind::parse(k)),
    ) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let paths = match AppPaths::discover() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("rclone-gdrive-manager hook: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let result = match phase.as_str() {
        "pre-run" => {
            // Bookkeeping problems must never stop a sync, so they only get logged.
            // An unsafe local folder is the one reason pre-run fails, which makes
            // systemd skip ExecStart; post-run then classifies it and blocks the job.
            if let Err(e) = hooks::pre_run(&paths, job, kind) {
                eprintln!("rclone-gdrive-manager hook pre-run {job}: {e:#}");
            }
            let cfg = AppConfig::load(&paths).unwrap_or_default();
            if let Err(reason) = hooks::check_local_folder(&paths, &cfg, job) {
                eprintln!("rclone-gdrive-manager: refusing to sync {job}: {reason}");
                return ExitCode::FAILURE;
            }
            hooks::adopt_listings(&paths, &cfg, job, kind);
            Ok(None)
        }
        "post-run" if hooks::skipped_by_condition() => Ok(None),
        "post-run" => {
            hooks::post_run(&paths, job, kind, ExitInfo::from_systemd_env(), "systemd").map(Some)
        }
        "run" => AppConfig::load(&paths)
            .and_then(|cfg| hooks::run_in_foreground(&paths, &cfg, job, kind))
            .map(Some),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(Some(post)) => {
            // Notify from the hook only when the app is not running (it notifies itself).
            if !is_locked(&paths.ui_lock_file()) {
                if post.newly_blocked == Some(BlockReason::UploadLimit) {
                    notify::send_blocking(
                        &format!("Paused until tomorrow: {job}"),
                        BlockReason::UploadLimit.advice(),
                        false,
                    );
                } else if let Some(reason) = post.newly_blocked {
                    notify::send_blocking(
                        &format!("Sync stopped: {job}"),
                        &format!("{} Open the app to review.", reason.title()),
                        true,
                    );
                } else if post.record.outcome == Outcome::Failed {
                    if let Some(gdrive_sync_core::runlog::Issue::AuthExpired(_)) =
                        &post.record.issue
                    {
                        notify::send_blocking(
                            &format!("Google authorization expired: {job}"),
                            "Open the app and re-authorize the remote.",
                            true,
                        );
                    }
                }
            }
            println!(
                "rclone-gdrive-manager: {job} {} -> {:?}",
                kind.as_str(),
                post.record.outcome
            );
            // `run` reports failure through its exit status so the transient unit shows it.
            if phase == "run" && post.record.outcome == Outcome::Failed {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rclone-gdrive-manager hook {phase} {job}: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Absolute path of this binary, embedded into generated units and the autostart
/// entry. Inside an AppImage the running binary lives on a temporary mount that
/// vanishes when the app exits, so the AppImage file itself ($APPIMAGE) is used.
pub fn current_exe() -> PathBuf {
    if let Some(appimage) = std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_file())
    {
        return appimage;
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .unwrap_or_else(|| PathBuf::from("/usr/bin/rclone-gdrive-manager"))
}
