//! The app's own configuration (`config.toml`): global settings and sync jobs.
//! rclone's `rclone.conf` and its OAuth tokens are never copied here.

use crate::perf::SpeedProfile;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::filters::{FilterMode, FilterRule};
use crate::paths::{write_atomic, AppPaths};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalSettings {
    /// rclone executable used in generated units and in-app runs.
    pub rclone_binary: PathBuf,
    /// Optional `--config` path when rclone.conf is not in the default location.
    pub rclone_config: Option<PathBuf>,
    /// Optional `--password-command` for an encrypted rclone.conf, so unattended runs work.
    pub rclone_password_command: Option<String>,
    pub default_interval_minutes: u32,
    pub default_debounce_secs: u32,
    pub default_max_delete_percent: u8,
    /// Give each running job a loopback-only RC server for live transfer stats.
    pub rc_enabled: bool,
    /// Job N's RC server listens on `127.0.0.1:(rc_base_port + rc_slot)`.
    pub rc_base_port: u16,
    pub poll_active_ms: u64,
    pub poll_idle_ms: u64,
    pub notify_failures: bool,
    pub notify_auth_problems: bool,
    pub notify_large_sync: bool,
    pub large_sync_threshold_files: u32,
    /// Consecutive failed runs before the watchdog raises a desktop notification.
    pub failure_notify_threshold: u32,
    /// A running job whose RC counters do not move for this long is reported as stalled.
    pub stall_timeout_minutes: u32,
    pub close_to_tray: bool,
    pub start_hidden: bool,
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            rclone_binary: PathBuf::from("/usr/bin/rclone"),
            rclone_config: None,
            rclone_password_command: None,
            default_interval_minutes: 15,
            default_debounce_secs: 8,
            default_max_delete_percent: 50,
            rc_enabled: true,
            rc_base_port: 5590,
            poll_active_ms: 1000,
            poll_idle_ms: 5000,
            notify_failures: true,
            notify_auth_problems: true,
            notify_large_sync: false,
            large_sync_threshold_files: 100,
            failure_notify_threshold: 3,
            stall_timeout_minutes: 30,
            close_to_tray: true,
            start_hidden: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum LogLevel {
    Debug,
    #[default]
    Info,
    Notice,
    Error,
}

impl LogLevel {
    pub const ALL: [LogLevel; 4] = [
        LogLevel::Debug,
        LogLevel::Info,
        LogLevel::Notice,
        LogLevel::Error,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Notice => "NOTICE",
            LogLevel::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Job {
    /// Unique id, used in unit names: `rclone-gdrive-<id>.service`. Never changes.
    pub id: String,
    pub display_name: String,
    /// rclone remote name without the colon, e.g. `gdrive`.
    pub remote: String,
    /// Path inside the remote, e.g. `MySyncFolder`. Empty means the remote root.
    pub remote_path: String,
    pub local_path: PathBuf,
    pub filter_mode: FilterMode,
    pub rules: Vec<FilterRule>,
    pub interval_minutes: u32,
    pub watch_enabled: bool,
    pub debounce_secs: u32,
    /// bisync `--max-delete`, a PERCENTAGE of files on either side.
    pub max_delete_percent: u8,
    pub check_filename: String,
    pub bwlimit: Option<String>,
    pub log_level: LogLevel,
    /// Further rclone flags, shell-quoted. Safety-relevant flags are rejected.
    pub extra_flags: String,
    /// Transfer speed profile; the user's extra_flags override its flags.
    pub speed: SpeedProfile,
    /// Enable the timer so syncing starts with the user session (or at boot with linger).
    pub start_on_login: bool,
    /// Offset from the RC base port; unique per job.
    pub rc_slot: u16,
    pub created: Option<DateTime<Local>>,
}

impl Default for Job {
    fn default() -> Self {
        let s = GlobalSettings::default();
        Self {
            id: String::new(),
            display_name: String::new(),
            remote: String::new(),
            remote_path: String::new(),
            local_path: PathBuf::new(),
            filter_mode: FilterMode::Exclude,
            rules: Vec::new(),
            interval_minutes: s.default_interval_minutes,
            watch_enabled: true,
            debounce_secs: s.default_debounce_secs,
            max_delete_percent: s.default_max_delete_percent,
            check_filename: "RCLONE_TEST".into(),
            bwlimit: None,
            log_level: LogLevel::Info,
            extra_flags: String::new(),
            speed: SpeedProfile::default(),
            start_on_login: true,
            rc_slot: 0,
            created: None,
        }
    }
}

/// Flags the user may not pass through `extra_flags`, because the app controls them
/// (safety checks, filters, logging, monitoring) or because they bypass safety.
const RESERVED_FLAGS: &[&str] = &[
    "--resync",
    "-1",
    "--force",
    "--dry-run",
    "-n",
    "--max-delete",
    "--check-access",
    "--check-filename",
    "--filters-file",
    "--filter",
    "--filter-from",
    "--include",
    "--include-from",
    "--exclude",
    "--exclude-from",
    "--files-from",
    "--files-from-raw",
    "--exclude-if-present",
    "--log-file",
    "--log-level",
    "-v",
    "-vv",
    "--verbose",
    "-q",
    "--quiet",
    "--rc",
    "--workdir",
    "--config",
    "--password-command",
    "--bwlimit",
    "--interactive",
    "-i",
];

impl Job {
    pub fn display_label(&self) -> &str {
        if self.display_name.trim().is_empty() {
            &self.id
        } else {
            &self.display_name
        }
    }

    /// `remote:path` as rclone expects it.
    pub fn remote_spec(&self) -> String {
        format!("{}:{}", self.remote, self.remote_path.trim_matches('/'))
    }

    /// Parse `extra_flags` into argv words.
    pub fn extra_flag_words(&self) -> Result<Vec<String>, String> {
        shell_words::split(&self.extra_flags).map_err(|e| format!("Additional flags: {e}"))
    }

    /// Every problem with this job, as user-facing messages. Empty means valid.
    pub fn validate(&self, other_jobs: &[Job]) -> Vec<String> {
        let mut errs = Vec::new();
        if !is_valid_job_id(&self.id) {
            errs.push(
                "Job ID must be 1-48 characters: lowercase letters, digits, '-' or '_', starting with a letter or digit."
                    .into(),
            );
        }
        if other_jobs.iter().any(|j| j.id == self.id) {
            errs.push(format!("A job with ID \"{}\" already exists.", self.id));
        }
        if self.remote.trim().is_empty() {
            errs.push("Choose an rclone remote.".into());
        } else if self.remote.contains(':') || self.remote.contains('/') {
            errs.push("Remote name must not contain ':' or '/'.".into());
        }
        if !self.local_path.is_absolute() {
            errs.push("Local path must be an absolute path.".into());
        } else if !self.local_path.is_dir() {
            errs.push(format!(
                "Local folder {} does not exist.",
                self.local_path.display()
            ));
        } else if self.local_path == Path::new("/")
            || dirs_home().as_deref() == Some(self.local_path.as_path())
        {
            errs.push("Refusing to sync the filesystem root or your whole home folder.".into());
        } else if let Some(reason) = crate::sysinfo::unsafe_local_folder(&self.local_path) {
            errs.push(reason);
        }
        for other in other_jobs {
            if other.local_path.starts_with(&self.local_path)
                || self.local_path.starts_with(&other.local_path)
            {
                errs.push(format!(
                    "Local folder overlaps job \"{}\" ({}); overlapping sync jobs would corrupt each other's state.",
                    other.id,
                    other.local_path.display()
                ));
            }
            if other.remote == self.remote {
                let a = other.remote_path.trim_matches('/');
                let b = self.remote_path.trim_matches('/');
                let overlaps = a.is_empty()
                    || b.is_empty()
                    || a == b
                    || a.starts_with(&format!("{b}/"))
                    || b.starts_with(&format!("{a}/"));
                if overlaps {
                    errs.push(format!(
                        "Remote path overlaps job \"{}\" ({}).",
                        other.id,
                        other.remote_spec()
                    ));
                }
            }
        }
        if self.interval_minutes == 0 {
            errs.push("Timer interval must be at least 1 minute.".into());
        }
        if self.debounce_secs == 0 || self.debounce_secs > 3600 {
            errs.push("Debounce must be between 1 and 3600 seconds.".into());
        }
        if self.max_delete_percent == 0 || self.max_delete_percent > 100 {
            errs.push("Max delete must be between 1 and 100 percent.".into());
        }
        if self.check_filename.trim().is_empty() || self.check_filename.contains('/') {
            errs.push("Check filename must be a plain file name.".into());
        }
        if let Some(bw) = &self.bwlimit {
            if bw.split_whitespace().count() != 1 {
                errs.push("Bandwidth limit must be a single rclone --bwlimit value, e.g. 10M or 08:00,512k.".into());
            }
        }
        match self.extra_flag_words() {
            Err(e) => errs.push(e),
            Ok(words) => {
                for w in words {
                    let name = w.split('=').next().unwrap_or(&w);
                    if RESERVED_FLAGS.contains(&name) || name.starts_with("--rc-") {
                        errs.push(format!(
                            "Flag {name} is managed by the app (safety, filters, logging or monitoring) and cannot be added here."
                        ));
                    }
                }
            }
        }
        errs
    }
}

fn dirs_home() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf())
}

pub fn is_valid_job_id(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.len() <= 48
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Turn a display name into a valid job id suggestion.
pub fn suggest_job_id(name: &str, existing: &[Job]) -> String {
    let mut base: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    while base.contains("--") {
        base = base.replace("--", "-");
    }
    let mut base = base.trim_matches('-').chars().take(40).collect::<String>();
    if base.is_empty() {
        base = "job".into();
    }
    let mut candidate = base.clone();
    let mut n = 2;
    while existing.iter().any(|j| j.id == candidate) {
        candidate = format!("{base}-{n}");
        n += 1;
    }
    candidate
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub settings: GlobalSettings,
    #[serde(rename = "job")]
    pub jobs: Vec<Job>,
}

impl AppConfig {
    pub fn load(paths: &AppPaths) -> Result<Self> {
        Self::load_from(&paths.config_file)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        let text = toml::to_string_pretty(self).context("serializing config")?;
        write_atomic(&paths.config_file, text.as_bytes(), 0o600)
            .with_context(|| format!("writing {}", paths.config_file.display()))
    }

    pub fn job(&self, id: &str) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    pub fn job_mut(&mut self, id: &str) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }

    /// The lowest RC slot not used by any job.
    pub fn next_rc_slot(&self) -> u16 {
        (0..u16::MAX)
            .find(|s| !self.jobs.iter().any(|j| j.rc_slot == *s))
            .unwrap_or(0)
    }

    pub fn rc_port(&self, job: &Job) -> u16 {
        self.settings.rc_base_port.saturating_add(job.rc_slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::Action;

    fn job(id: &str, local: &Path, remote_path: &str) -> Job {
        Job {
            id: id.into(),
            remote: "gdrive".into(),
            remote_path: remote_path.into(),
            local_path: local.to_path_buf(),
            ..Job::default()
        }
    }

    #[test]
    fn config_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_roots(&tmp.path().join("c"), &tmp.path().join("s"));
        paths.ensure().unwrap();
        let mut cfg = AppConfig::default();
        let mut j = job("docs", tmp.path(), "Docs");
        j.rules.push(FilterRule::exclude_folder("big"));
        j.rules.push(FilterRule::pattern(Action::Exclude, "*.tmp"));
        j.bwlimit = Some("10M".into());
        cfg.jobs.push(j);
        cfg.save(&paths).unwrap();
        let loaded = AppConfig::load(&paths).unwrap();
        assert_eq!(loaded, cfg);
        let mode = std::fs::metadata(&paths.config_file).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn missing_config_is_default() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = AppConfig::load_from(&tmp.path().join("nope.toml")).unwrap();
        assert!(cfg.jobs.is_empty());
        assert_eq!(cfg.settings.default_max_delete_percent, 50);
    }

    #[test]
    fn job_ids() {
        assert!(is_valid_job_id("my-docs_2"));
        assert!(!is_valid_job_id("My Docs"));
        assert!(!is_valid_job_id("-x"));
        assert!(!is_valid_job_id(""));
        assert_eq!(suggest_job_id("My Docs!", &[]), "my-docs");
        let existing = vec![Job {
            id: "my-docs".into(),
            ..Job::default()
        }];
        assert_eq!(suggest_job_id("My Docs", &existing), "my-docs-2");
    }

    #[test]
    fn validation_rejects_reserved_flags_and_overlaps() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        std::fs::create_dir_all(a.join("inner")).unwrap();
        let mut j = job("x", &a, "X");
        assert!(j.validate(&[]).is_empty(), "{:?}", j.validate(&[]));
        j.extra_flags = "--transfers 8 --force".into();
        let errs = j.validate(&[]);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("--force"));
        j.extra_flags = "--rc-addr=:1 --max-delete=100".into();
        assert_eq!(j.validate(&[]).len(), 2);
        j.extra_flags = "--drive-chunk-size 64M".into();
        let other = job("y", &a.join("inner"), "Y");
        assert!(j
            .validate(&[other])
            .iter()
            .any(|e| e.contains("overlaps job")));
        let other = job("y", &tmp.path().join("b"), "X/sub");
        assert!(j
            .validate(&[other])
            .iter()
            .any(|e| e.contains("Remote path overlaps")));
    }

    #[test]
    fn rc_slots_are_unique() {
        let mut cfg = AppConfig::default();
        cfg.jobs.push(Job {
            id: "a".into(),
            rc_slot: 0,
            ..Job::default()
        });
        cfg.jobs.push(Job {
            id: "b".into(),
            rc_slot: 2,
            ..Job::default()
        });
        assert_eq!(cfg.next_rc_slot(), 1);
        assert_eq!(cfg.rc_port(&cfg.jobs[1]), 5592);
    }
}
