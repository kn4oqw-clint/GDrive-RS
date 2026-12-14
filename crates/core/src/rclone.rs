//! Building rclone bisync command lines and running rclone processes.
//!
//! The same builder produces the systemd `ExecStart=` line and the commands the app
//! runs itself (dry runs, resync, force), so the safety flags can never drift apart.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{AppConfig, Job};
use crate::paths::AppPaths;
use crate::perf::perf_args;
use crate::LOCKED_EXIT_CODE;

pub const FLOCK: &str = "/usr/bin/flock";

/// Minimum rclone release with `bisync`.
pub const MIN_BISYNC_VERSION: (u32, u32) = (1, 58);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    /// Normal bisync run (timer, file watcher or "Sync now").
    Sync,
    /// Normal bisync with `--dry-run`.
    DryRun,
    /// `--resync` establishing a new baseline.
    Resync,
    /// `--resync --dry-run`, shown to the user before a resync.
    ResyncDryRun,
    /// `--force`, bypassing `--max-delete` after the user reviewed a dry run.
    Force,
    /// `--force --dry-run`.
    ForceDryRun,
}

impl RunKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RunKind::Sync => "sync",
            RunKind::DryRun => "dry-run",
            RunKind::Resync => "resync",
            RunKind::ResyncDryRun => "resync-dry-run",
            RunKind::Force => "force",
            RunKind::ForceDryRun => "force-dry-run",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [
            Self::Sync,
            Self::DryRun,
            Self::Resync,
            Self::ResyncDryRun,
            Self::Force,
            Self::ForceDryRun,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    }
    pub fn is_dry_run(self) -> bool {
        matches!(
            self,
            RunKind::DryRun | RunKind::ResyncDryRun | RunKind::ForceDryRun
        )
    }
    /// The real run a dry run previews.
    pub fn real_counterpart(self) -> Self {
        match self {
            RunKind::DryRun => RunKind::Sync,
            RunKind::ResyncDryRun => RunKind::Resync,
            RunKind::ForceDryRun => RunKind::Force,
            k => k,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            RunKind::Sync => "Sync",
            RunKind::DryRun => "Preview",
            RunKind::Resync => "Full sync (both sides)",
            RunKind::ResyncDryRun => "Full sync preview",
            RunKind::Force => "Forced sync",
            RunKind::ForceDryRun => "Forced sync preview",
        }
    }
}

/// Where a run's output goes and whether it gets an RC server.
#[derive(Debug, Clone, Default)]
pub struct ArgOptions {
    pub log_file: Option<PathBuf>,
    pub rc_port: Option<u16>,
}

/// The bisync argv after the rclone binary. Order: paths, safety flags, filters,
/// logging, monitoring, mode flags, then user extras (already validated).
pub fn bisync_args(
    cfg: &AppConfig,
    job: &Job,
    paths: &AppPaths,
    kind: RunKind,
    opts: &ArgOptions,
) -> Result<Vec<String>> {
    let s = &cfg.settings;
    let mut a: Vec<String> = vec![
        "bisync".into(),
        job.local_path.to_string_lossy().into_owned(),
        job.remote_spec(),
        "--check-access".into(),
        format!("--check-filename={}", job.check_filename),
        format!("--max-delete={}", job.max_delete_percent),
        format!("--filters-file={}", paths.filter_file(&job.id).display()),
        // Native Google Docs/Sheets/Slides have no real size or content to sync, and
        // uploading their exports over them fails or converts them. They stay in Drive.
        // Backend flags are global, so this is harmless for non-Drive remotes.
        "--drive-skip-gdocs".into(),
        format!("--log-level={}", job.log_level.as_str()),
    ];
    if let Some(log) = &opts.log_file {
        a.push(format!("--log-file={}", log.display()));
    }
    if let Some(port) = opts.rc_port {
        a.push("--rc".into());
        a.push(format!("--rc-addr=127.0.0.1:{port}"));
    }
    match kind {
        RunKind::Sync => {}
        RunKind::DryRun => a.push("--dry-run".into()),
        RunKind::Resync => a.push("--resync".into()),
        RunKind::ResyncDryRun => a.extend(["--resync".into(), "--dry-run".into()]),
        RunKind::Force => a.push("--force".into()),
        RunKind::ForceDryRun => a.extend(["--force".into(), "--dry-run".into()]),
    }
    let extras = job.extra_flag_words().map_err(anyhow::Error::msg)?;
    let full = matches!(kind, RunKind::Resync | RunKind::ResyncDryRun);
    a.extend(perf_args(job.speed, full, &extras));
    if let Some(bw) = job.bwlimit.as_deref().filter(|b| !b.trim().is_empty()) {
        a.push(format!("--bwlimit={}", bw.trim()));
    }
    if let Some(conf) = &s.rclone_config {
        a.push(format!("--config={}", conf.display()));
    }
    if let Some(pc) = s
        .rclone_password_command
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        a.push(format!("--password-command={}", pc.trim()));
    }
    a.extend(extras);
    Ok(a)
}

/// Full argv (program first) wrapped in `flock -n`, so two runs of one job can never
/// overlap no matter who starts them. A held lock exits with [`LOCKED_EXIT_CODE`].
pub fn locked_bisync_argv(
    cfg: &AppConfig,
    job: &Job,
    paths: &AppPaths,
    kind: RunKind,
    opts: &ArgOptions,
) -> Result<Vec<String>> {
    let mut argv = vec![
        FLOCK.to_string(),
        "-n".into(),
        "-E".into(),
        LOCKED_EXIT_CODE.to_string(),
        paths.lock_file(&job.id).to_string_lossy().into_owned(),
        cfg.settings.rclone_binary.to_string_lossy().into_owned(),
    ];
    argv.extend(bisync_args(cfg, job, paths, kind, opts)?);
    Ok(argv)
}

/// argv (program first, under the job's flock) for the step that runs before every
/// `--resync`: copy from the remote every file that is NEWER there or exists only
/// there, moving each replaced local file into `backup_dir`. rclone 1.60's resync
/// otherwise lets an older local copy overwrite a newer Drive version. Never deletes.
/// User extra flags are left out because they may be bisync-only flags that `copy`
/// rejects.
pub fn newer_from_remote_argv(
    cfg: &AppConfig,
    job: &Job,
    paths: &AppPaths,
    dry_run: bool,
    log_file: Option<&Path>,
    backup_dir: &Path,
) -> Vec<String> {
    let mut a = vec![
        FLOCK.to_string(),
        "-n".into(),
        "-E".into(),
        LOCKED_EXIT_CODE.to_string(),
        paths.lock_file(&job.id).to_string_lossy().into_owned(),
        cfg.settings.rclone_binary.to_string_lossy().into_owned(),
        "copy".into(),
        job.remote_spec(),
        job.local_path.to_string_lossy().into_owned(),
        "--update".into(),
        // Same rules file as bisync; `--filters-file` is bisync-only, `copy` reads it
        // through the global `--filter-from` (identical "+ / -" line format).
        format!("--filter-from={}", paths.filter_file(&job.id).display()),
        "--drive-skip-gdocs".into(),
        "--log-level=INFO".into(),
    ];
    if let Some(log) = log_file {
        a.push(format!("--log-file={}", log.display()));
    }
    if dry_run {
        a.push("--dry-run".into());
    } else {
        a.push(format!("--backup-dir={}", backup_dir.display()));
    }
    // Part of a full re-sync, so it gets the same speed flags. Flags the user set
    // are left out here too (their extras are bisync-only and not passed to copy).
    let user = job.extra_flag_words().unwrap_or_default();
    a.extend(perf_args(job.speed, true, &user));
    if let Some(bw) = job.bwlimit.as_deref().filter(|b| !b.trim().is_empty()) {
        a.push(format!("--bwlimit={}", bw.trim()));
    }
    if let Some(conf) = &cfg.settings.rclone_config {
        a.push(format!("--config={}", conf.display()));
    }
    if let Some(pc) = cfg
        .settings
        .rclone_password_command
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        a.push(format!("--password-command={}", pc.trim()));
    }
    a
}

/// Base `rclone` command honoring the global `--config` / `--password-command`.
pub fn rclone_command(cfg: &AppConfig) -> Command {
    let mut cmd = Command::new(&cfg.settings.rclone_binary);
    if let Some(conf) = &cfg.settings.rclone_config {
        cmd.arg(format!("--config={}", conf.display()));
    }
    if let Some(pc) = cfg
        .settings
        .rclone_password_command
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        cmd.arg(format!("--password-command={}", pc.trim()));
    }
    cmd
}

/// Run an rclone command to completion, returning stdout or an error with stderr.
pub fn run_capture(mut cmd: Command) -> Result<String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {:?}", cmd.get_program()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "{}",
            last_meaningful_line(&err).unwrap_or_else(|| format!("exited with {}", out.status))
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn last_meaningful_line(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.to_string())
}

/// Handle to a running streamed process; lets the UI cancel it.
#[derive(Clone)]
pub struct ProcessHandle {
    child: Arc<Mutex<Option<Child>>>,
}

impl ProcessHandle {
    /// Ask the process to stop (SIGTERM so rclone can clean up).
    pub fn cancel(&self) {
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
        }
    }
}

/// Spawn a process with merged stdout/stderr delivered line by line to `on_line`
/// (called from a reader thread). `on_exit` receives the exit code (None = killed).
pub fn spawn_streaming(
    mut cmd: Command,
    on_line: impl Fn(String) + Send + Sync + 'static,
    on_exit: impl FnOnce(Option<i32>) + Send + 'static,
) -> Result<ProcessHandle> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {:?}", cmd.get_program()))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let handle = ProcessHandle {
        child: Arc::new(Mutex::new(Some(child))),
    };
    let on_line = Arc::new(on_line);
    let readers: Vec<_> = [
        Box::new(stdout) as Box<dyn std::io::Read + Send>,
        Box::new(stderr),
    ]
    .into_iter()
    .map(|stream| {
        let on_line = on_line.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                match line {
                    Ok(l) => on_line(l),
                    Err(_) => break,
                }
            }
        })
    })
    .collect();
    let waiter = handle.child.clone();
    std::thread::spawn(move || {
        for r in readers {
            let _ = r.join();
        }
        let status = waiter.lock().unwrap().as_mut().map(|c| c.wait());
        waiter.lock().unwrap().take();
        on_exit(status.and_then(|s| s.ok()).and_then(|s| s.code()));
    });
    Ok(handle)
}

/// `(major, minor, patch, full first line)` from `rclone version`.
pub fn rclone_version(binary: &Path) -> Result<((u32, u32, u32), String)> {
    let out = run_capture({
        let mut c = Command::new(binary);
        c.arg("version");
        c
    })?;
    let first = out.lines().next().unwrap_or_default().to_string();
    let ver =
        parse_version(&first).with_context(|| format!("unrecognized version output: {first}"))?;
    Ok((ver, first))
}

pub fn parse_version(line: &str) -> Option<(u32, u32, u32)> {
    let v = line
        .split_whitespace()
        .find(|w| w.starts_with('v'))?
        .trim_start_matches('v');
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u32>().ok());
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LogLevel;

    fn fixture() -> (AppConfig, Job, AppPaths) {
        let paths = AppPaths::from_roots(
            Path::new("/home/u/.config"),
            Path::new("/home/u/.local/state"),
        );
        let job = Job {
            id: "docs".into(),
            remote: "gdrive".into(),
            remote_path: "/My Docs/".into(),
            local_path: PathBuf::from("/home/u/Docs"),
            max_delete_percent: 25,
            bwlimit: Some("10M".into()),
            log_level: LogLevel::Info,
            extra_flags: "--drive-chunk-size 64M".into(),
            ..Job::default()
        };
        let mut cfg = AppConfig::default();
        cfg.jobs.push(job.clone());
        (cfg, job, paths)
    }

    #[test]
    fn sync_args_contain_all_safety_flags() {
        let (cfg, job, paths) = fixture();
        let a = bisync_args(&cfg, &job, &paths, RunKind::Sync, &ArgOptions::default()).unwrap();
        assert_eq!(&a[..3], &["bisync", "/home/u/Docs", "gdrive:My Docs"]);
        for f in [
            "--check-access",
            "--check-filename=RCLONE_TEST",
            "--max-delete=25",
            "--filters-file=/home/u/.config/rclone-gdrive-manager/filters/docs.filter",
            "--bwlimit=10M",
            "--drive-skip-gdocs",
            "--drive-chunk-size",
            "64M",
        ] {
            assert!(a.contains(&f.to_string()), "missing {f} in {a:?}");
        }
        assert!(!a
            .iter()
            .any(|x| x == "--resync" || x == "--force" || x == "--dry-run"));
    }

    #[test]
    fn speed_profile_flags_go_before_user_flags() {
        let (cfg, mut job, paths) = fixture();
        let opts = ArgOptions::default();
        let a = bisync_args(&cfg, &job, &paths, RunKind::Resync, &opts).unwrap();
        for f in [
            "--transfers=8",
            "--checkers=16",
            "--fast-list",
            "--order-by=size,ascending",
            "--drive-stop-on-upload-limit",
        ] {
            assert!(a.contains(&f.to_string()), "missing {f} in {a:?}");
        }
        // The user's --drive-chunk-size wins: the profile does not pass its own.
        assert!(!a.iter().any(|x| x.starts_with("--drive-chunk-size=")));
        let pos = |w: &str| a.iter().position(|x| x == w).unwrap();
        assert!(pos("--transfers=8") < pos("--drive-chunk-size"));
        let a = bisync_args(&cfg, &job, &paths, RunKind::Sync, &opts).unwrap();
        assert!(a.contains(&"--transfers=4".to_string()));
        assert!(!a.iter().any(|x| x.starts_with("--order-by")));
        job.speed = crate::perf::SpeedProfile::Gentle;
        let a = bisync_args(&cfg, &job, &paths, RunKind::Resync, &opts).unwrap();
        assert!(a.contains(&"--transfers=2".to_string()));
        assert!(!a.contains(&"--fast-list".to_string()));
        job.speed = crate::perf::SpeedProfile::Balanced;
        let c = newer_from_remote_argv(&cfg, &job, &paths, true, None, Path::new("/b"));
        assert!(c.contains(&"--transfers=8".to_string()));
        assert!(
            !c.iter().any(|x| x == "64M"),
            "user extras stay out of copy"
        );
    }

    #[test]
    fn mode_flags_per_kind() {
        let (cfg, job, paths) = fixture();
        let has = |k: RunKind, flag: &str| {
            bisync_args(&cfg, &job, &paths, k, &ArgOptions::default())
                .unwrap()
                .contains(&flag.to_string())
        };
        assert!(has(RunKind::ResyncDryRun, "--resync") && has(RunKind::ResyncDryRun, "--dry-run"));
        assert!(has(RunKind::Resync, "--resync") && !has(RunKind::Resync, "--dry-run"));
        assert!(has(RunKind::Force, "--force"));
        assert!(has(RunKind::DryRun, "--dry-run"));
        assert!(has(RunKind::Sync, "--check-access"));
    }

    #[test]
    fn rc_and_log_options() {
        let (cfg, job, paths) = fixture();
        let opts = ArgOptions {
            log_file: Some("/tmp/x.log".into()),
            rc_port: Some(5591),
        };
        let a = bisync_args(&cfg, &job, &paths, RunKind::Sync, &opts).unwrap();
        assert!(a.contains(&"--log-file=/tmp/x.log".to_string()));
        assert!(a.contains(&"--rc".to_string()));
        assert!(a.contains(&"--rc-addr=127.0.0.1:5591".to_string()));
        assert!(!a.iter().any(|x| x == "--rc-no-auth"));
    }

    #[test]
    fn newer_from_remote_copies_down_with_backup_and_never_syncs() {
        let (cfg, job, paths) = fixture();
        let backup =
            Path::new("/home/u/.local/state/rclone-gdrive-manager/backups/docs/20261214-120000");
        let real = newer_from_remote_argv(&cfg, &job, &paths, false, None, backup);
        assert_eq!(real[5], "/usr/bin/rclone");
        assert_eq!(
            &real[6..9],
            &["copy", "gdrive:My Docs", "/home/u/Docs"],
            "remote to local"
        );
        assert!(real.contains(&"--update".to_string()));
        assert!(real.contains(&"--drive-skip-gdocs".to_string()));
        assert!(real.contains(&format!("--backup-dir={}", backup.display())));
        assert!(!real
            .iter()
            .any(|a| a == "sync" || a == "--delete-during" || a == "--dry-run"));
        assert!(
            !real.iter().any(|a| a == "--drive-chunk-size"),
            "bisync extras are not passed to copy"
        );
        let dry = newer_from_remote_argv(&cfg, &job, &paths, true, None, backup);
        assert!(dry.contains(&"--dry-run".to_string()));
        assert!(!dry.iter().any(|a| a.starts_with("--backup-dir")));
    }

    #[test]
    fn locked_argv_wraps_with_flock() {
        let (cfg, job, paths) = fixture();
        let a =
            locked_bisync_argv(&cfg, &job, &paths, RunKind::Sync, &ArgOptions::default()).unwrap();
        assert_eq!(
            &a[..6],
            &[
                FLOCK,
                "-n",
                "-E",
                "75",
                "/home/u/.local/state/rclone-gdrive-manager/locks/docs.lock",
                "/usr/bin/rclone"
            ]
        );
        assert_eq!(a[6], "bisync");
    }

    #[test]
    fn version_parsing() {
        assert_eq!(parse_version("rclone v1.60.1-DEV"), Some((1, 60, 1)));
        assert_eq!(parse_version("rclone v1.68.2"), Some((1, 68, 2)));
        assert_eq!(parse_version("garbage"), None);
    }

    #[test]
    fn run_kind_roundtrip() {
        for k in [
            RunKind::Sync,
            RunKind::DryRun,
            RunKind::Resync,
            RunKind::ResyncDryRun,
            RunKind::Force,
            RunKind::ForceDryRun,
        ] {
            assert_eq!(RunKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(RunKind::ResyncDryRun.real_counterpart(), RunKind::Resync);
    }
}
