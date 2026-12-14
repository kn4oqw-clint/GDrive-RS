//! Filesystem locations used by the app. All of them are per-user.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

use crate::APP_NAME;

/// Environment variables that override the config/state roots. The generated units
/// set them, so hooks run by systemd always agree with the app on where things live,
/// even when the app was started with non-default XDG directories.
pub const ENV_CONFIG_ROOT: &str = "RCLONE_GDRIVE_MANAGER_CONFIG_ROOT";
pub const ENV_STATE_ROOT: &str = "RCLONE_GDRIVE_MANAGER_STATE_ROOT";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    /// XDG config root (`~/.config`), exported to hooks.
    pub config_root: PathBuf,
    /// XDG state root (`~/.local/state`), exported to hooks.
    pub state_root: PathBuf,
    /// `~/.config/rclone-gdrive-manager`
    pub config_dir: PathBuf,
    /// `~/.config/rclone-gdrive-manager/config.toml`
    pub config_file: PathBuf,
    /// `~/.config/rclone-gdrive-manager/filters`, one filter file per job.
    pub filters_dir: PathBuf,
    /// `~/.local/state/rclone-gdrive-manager`
    pub state_dir: PathBuf,
    /// Per-job state JSON and the `.paused` / `.blocked` marker files the units check.
    pub jobs_state_dir: PathBuf,
    /// Per-job rclone log files.
    pub log_dir: PathBuf,
    /// Per-job `flock` lock files that serialize every bisync of a job.
    pub lock_dir: PathBuf,
    /// `~/.config/systemd/user`
    pub unit_dir: PathBuf,
    /// `~/.config/autostart`
    pub autostart_dir: PathBuf,
}

impl AppPaths {
    /// Resolve the locations for the current user: the override variables first,
    /// then the standard XDG locations.
    pub fn discover() -> Result<Self> {
        let base = directories::BaseDirs::new()
            .ok_or_else(|| anyhow!("cannot determine the home directory"))?;
        let from_env = |var: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let config_root =
            from_env(ENV_CONFIG_ROOT).unwrap_or_else(|| base.config_dir().to_path_buf());
        let state_root = from_env(ENV_STATE_ROOT).unwrap_or_else(|| {
            base.state_dir()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| base.home_dir().join(".local/state"))
        });
        Ok(Self::from_roots(&config_root, &state_root))
    }

    /// Build the layout under explicit roots (used by tests and by `discover`).
    pub fn from_roots(config_root: &Path, state_root: &Path) -> Self {
        let config_dir = config_root.join(APP_NAME);
        let state_dir = state_root.join(APP_NAME);
        Self {
            config_root: config_root.to_path_buf(),
            state_root: state_root.to_path_buf(),
            config_file: config_dir.join("config.toml"),
            filters_dir: config_dir.join("filters"),
            config_dir,
            jobs_state_dir: state_dir.join("jobs"),
            log_dir: state_dir.join("logs"),
            lock_dir: state_dir.join("locks"),
            state_dir,
            unit_dir: config_root.join("systemd/user"),
            autostart_dir: config_root.join("autostart"),
        }
    }

    /// Create every directory with user-only permissions where the content is private.
    pub fn ensure(&self) -> io::Result<()> {
        for dir in [
            &self.config_dir,
            &self.filters_dir,
            &self.state_dir,
            &self.jobs_state_dir,
            &self.log_dir,
            &self.lock_dir,
        ] {
            create_private_dir(dir)?;
        }
        fs::create_dir_all(&self.unit_dir)?;
        Ok(())
    }

    pub fn filter_file(&self, job_id: &str) -> PathBuf {
        self.filters_dir.join(format!("{job_id}.filter"))
    }
    pub fn log_file(&self, job_id: &str) -> PathBuf {
        self.log_dir.join(format!("{job_id}.log"))
    }
    pub fn lock_file(&self, job_id: &str) -> PathBuf {
        self.lock_dir.join(format!("{job_id}.lock"))
    }
    /// Where local files replaced by newer Drive versions go during a resync.
    pub fn backup_dir(&self, job_id: &str, stamp: &str) -> PathBuf {
        self.state_dir.join("backups").join(job_id).join(stamp)
    }
    pub fn job_state_file(&self, job_id: &str) -> PathBuf {
        self.jobs_state_dir.join(format!("{job_id}.json"))
    }
    pub fn paused_marker(&self, job_id: &str) -> PathBuf {
        self.jobs_state_dir.join(format!("{job_id}.paused"))
    }
    pub fn blocked_marker(&self, job_id: &str) -> PathBuf {
        self.jobs_state_dir.join(format!("{job_id}.blocked"))
    }
    /// Held (flock) by the running GUI so hooks know whether to notify on their own.
    pub fn ui_lock_file(&self) -> PathBuf {
        self.state_dir.join("ui.lock")
    }
}

/// `mkdir -p` with mode 0700 on directories it creates, and tightens an existing one.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Write a file atomically (temp file + rename) with the given mode.
pub fn write_atomic(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(contents)?;
        f.sync_all()?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, path)
}
