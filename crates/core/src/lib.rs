//! GTK-free core of rclone-gdrive-manager.
//!
//! Everything that can be tested without a display lives here: the job and settings
//! model, filter file generation and matching, systemd unit rendering and control,
//! rclone command construction, run-log classification, RC API parsing, the file
//! watcher with debounce, and the watchdog that turns raw observations into a status.

pub mod config;
pub mod filters;
pub mod hooks;
pub mod inventory;
pub mod listings;
pub mod paths;
pub mod perf;
pub mod preview;
pub mod rc;
pub mod rclone;
pub mod remote;
pub mod runlog;
pub mod state;
pub mod status;
pub mod sysinfo;
pub mod units;
pub mod watcher;

pub use config::{AppConfig, GlobalSettings, Job};
pub use paths::AppPaths;

/// Name used for directories, the binary and the desktop file.
pub const APP_NAME: &str = "rclone-gdrive-manager";
/// GTK application id, also used for the desktop file and icon names.
pub const APP_ID: &str = "family.thechance.RcloneGDriveManager";
/// Every unit the app generates starts with this prefix.
pub const UNIT_PREFIX: &str = "rclone-gdrive-";
/// Exit code `flock -E` returns when another run of the same job holds the lock.
pub const LOCKED_EXIT_CODE: i32 = 75;
