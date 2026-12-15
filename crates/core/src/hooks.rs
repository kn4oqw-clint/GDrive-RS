//! Hooks run by systemd around every bisync (`<exe> hook pre-run|post-run|run ...`).
//!
//! They work without the GUI: the post-run hook classifies the run from its log,
//! records it in the job state, and writes the `.blocked` marker on critical errors,
//! which stops further automatic runs via the unit's `ConditionPathExists=!`.

use std::os::unix::process::CommandExt;
use std::process::Command;

use anyhow::{bail, Context, Result};
use chrono::Local;

use crate::config::AppConfig;
use crate::paths::AppPaths;
use crate::rclone::{locked_bisync_argv, newer_from_remote_argv, ArgOptions, RunKind};
use crate::runlog::{self, analyze_run, Issue};
use crate::state::{BlockReason, Outcome, RunRecord, StateStore};
use crate::LOCKED_EXIT_CODE;

/// Bytes of log read back when classifying a run.
const ANALYZE_TAIL: u64 = 4 * 1024 * 1024;

/// What a finished run produced, for callers that notify the user.
#[derive(Debug, Clone)]
pub struct PostRun {
    pub record: RunRecord,
    pub newly_blocked: Option<BlockReason>,
}

pub fn pre_run(paths: &AppPaths, job_id: &str, kind: RunKind) -> Result<()> {
    paths.ensure()?;
    let log = paths.log_file(job_id);
    runlog::rotate_if_large(&log).ok();
    runlog::append(&log, &[runlog::start_marker(kind)])?;
    StateStore::new(paths).update(job_id, |s| {
        if !kind.is_dry_run() {
            s.current_run_started = Some(Local::now());
            s.current_run_kind = Some(kind);
        }
    })?;
    Ok(())
}

/// Exit information as systemd passes it to `ExecStopPost=` (`$EXIT_CODE`,
/// `$EXIT_STATUS`), or as observed directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitInfo {
    Exited(i32),
    Signaled(String),
    Unknown,
}

/// True when systemd skipped the run via `ExecCondition=` (paused or blocked job).
/// `ExecStopPost=` still runs in that case and must not record anything.
pub fn skipped_by_condition() -> bool {
    std::env::var("SERVICE_RESULT").is_ok_and(|r| r == "exec-condition")
}

impl ExitInfo {
    pub fn from_systemd_env() -> Self {
        let code = std::env::var("EXIT_CODE").unwrap_or_default();
        let status = std::env::var("EXIT_STATUS").unwrap_or_default();
        match code.as_str() {
            "exited" => status
                .parse()
                .map(ExitInfo::Exited)
                .unwrap_or(ExitInfo::Unknown),
            "killed" | "dumped" => ExitInfo::Signaled(status),
            _ => ExitInfo::Unknown,
        }
    }

    fn code(&self) -> Option<i32> {
        match self {
            ExitInfo::Exited(c) => Some(*c),
            _ => None,
        }
    }
}

pub fn post_run(
    paths: &AppPaths,
    job_id: &str,
    kind: RunKind,
    exit: ExitInfo,
    origin: &str,
) -> Result<PostRun> {
    let log = paths.log_file(job_id);
    let text = runlog::read_tail(&log, ANALYZE_TAIL)?;
    let lines = runlog::last_run_lines(&text);
    let store = StateStore::new(paths);
    let started = store.load(job_id).current_run_started;

    let (outcome, issue, copies, deletes) = if exit == ExitInfo::Exited(LOCKED_EXIT_CODE) {
        (Outcome::Skipped, None, 0, 0)
    } else if matches!(exit, ExitInfo::Signaled(_)) {
        (
            Outcome::Cancelled,
            Some(Issue::Other(
                "The run was stopped before it finished.".into(),
            )),
            0,
            0,
        )
    } else {
        let a = analyze_run(&lines, exit.code());
        let outcome = if a.success {
            Outcome::Success
        } else {
            Outcome::Failed
        };
        (outcome, a.issue, a.copies, a.deletes)
    };
    let result_word = match outcome {
        Outcome::Success => "success",
        Outcome::Failed => "failed",
        Outcome::Skipped => "skipped-locked",
        Outcome::Cancelled => "cancelled",
    };
    runlog::append(&log, &[runlog::end_marker(kind, result_word)]).ok();

    let record = RunRecord {
        kind,
        started,
        finished: Local::now(),
        outcome,
        exit_code: exit.code(),
        issue: issue.clone(),
        copies,
        deletes,
        origin: origin.to_string(),
    };
    store.update(job_id, |s| s.record(record.clone()))?;

    let mut newly_blocked = None;
    if !kind.is_dry_run() {
        if let Some(reason) = issue
            .as_ref()
            .filter(|i| i.blocks_automatic_runs())
            .and_then(BlockReason::from_issue)
        {
            if store.blocked(job_id).is_none() {
                newly_blocked = Some(reason);
            }
            store.block(
                job_id,
                reason,
                issue.as_ref().map(Issue::message).unwrap_or_default(),
            )?;
        } else if outcome == Outcome::Success && matches!(kind, RunKind::Resync | RunKind::Force) {
            store.clear_block(job_id)?;
        }
    }
    Ok(PostRun {
        record,
        newly_blocked,
    })
}

/// Run a bisync to completion inside a transient unit (`systemd-run ... hook run`).
/// Refuse to run when the job's local folder is not on a local disk (an rclone or
/// other FUSE mount). Logs a refusal line that `runlog::analyze_run` classifies as
/// `Issue::UnsafeLocalPath`, so the post-run hook blocks the job. Call after `pre_run`.
/// Before a run: keep the job's prior bisync listings under the name this run uses
/// (see `listings`). Never stops a run: problems are only reported on stderr, and
/// bisync then behaves as it would have without this.
pub fn adopt_listings(paths: &AppPaths, cfg: &AppConfig, job_id: &str, kind: RunKind) {
    let Some(job) = cfg.job(job_id) else {
        return;
    };
    match crate::listings::adopt_newest(cfg, job, paths, kind) {
        Ok(Some(a)) => {
            let line = format!(
                "INFO  : rclone-gdrive-manager: bisync listings carried over after a change of rclone backend flags: {} -> {}",
                a.from, a.to
            );
            runlog::append(&paths.log_file(job_id), &[line]).ok();
        }
        Ok(None) => {}
        Err(e) => eprintln!("rclone-gdrive-manager: carrying over listings for {job_id}: {e:#}"),
    }
}

pub fn check_local_folder(paths: &AppPaths, cfg: &AppConfig, job_id: &str) -> Result<(), String> {
    let Some(job) = cfg.job(job_id) else {
        return Ok(());
    };
    match crate::sysinfo::unsafe_local_folder(&job.local_path) {
        None => Ok(()),
        Some(reason) => {
            let line = format!(
                "{} ERROR : {} {reason}",
                Local::now().format("%Y/%m/%d %H:%M:%S"),
                runlog::REFUSAL_PREFIX
            );
            runlog::append(&paths.log_file(job_id), &[line]).ok();
            Err(reason)
        }
    }
}

pub fn run_in_foreground(
    paths: &AppPaths,
    cfg: &AppConfig,
    job_id: &str,
    kind: RunKind,
) -> Result<PostRun> {
    let job = cfg
        .job(job_id)
        .with_context(|| format!("no job {job_id}"))?;
    if kind.is_dry_run() {
        bail!("dry runs are shown in the app, not run in the background");
    }
    pre_run(paths, job_id, kind)?;
    if check_local_folder(paths, cfg, job_id).is_err() {
        return post_run(paths, job_id, kind, ExitInfo::Exited(1), "transient");
    }
    adopt_listings(paths, cfg, job_id, kind);
    // Survive the SIGTERM systemd sends the whole unit on stop, so the outcome still
    // gets recorded; rclone itself gets default signal handling back (run_child).
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    if kind == RunKind::Resync {
        // Newer wins: bring down files that are newer on the remote first, so the
        // resync (where local wins) cannot overwrite them with older local copies.
        let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
        let log = paths.log_file(job_id);
        let argv = newer_from_remote_argv(
            cfg,
            job,
            paths,
            false,
            Some(&log),
            &paths.backup_dir(job_id, &stamp),
        );
        let exit = run_child(&argv)?;
        if exit != ExitInfo::Exited(0) {
            return post_run(paths, job_id, kind, exit, "transient");
        }
    }
    let rc_port = cfg.settings.rc_enabled.then(|| cfg.rc_port(job));
    let argv = locked_bisync_argv(
        cfg,
        job,
        paths,
        kind,
        &ArgOptions {
            log_file: Some(paths.log_file(job_id)),
            rc_port,
        },
    )?;
    let exit = run_child(&argv)?;
    post_run(paths, job_id, kind, exit, "transient")
}

/// Run argv to completion with default SIGTERM handling restored in the child.
fn run_child(argv: &[String]) -> Result<ExitInfo> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            Ok(())
        });
    }
    let status = cmd
        .status()
        .with_context(|| format!("starting {}", argv[0]))?;
    Ok(match status.code() {
        Some(c) => ExitInfo::Exited(c),
        None => {
            use std::os::unix::process::ExitStatusExt;
            ExitInfo::Signaled(status.signal().map(|s| s.to_string()).unwrap_or_default())
        }
    })
}

/// Record a run the app executed itself (dry runs): write its output to the job log
/// between markers and fold it into the state.
pub fn record_app_run(
    paths: &AppPaths,
    job_id: &str,
    kind: RunKind,
    output: &[String],
    exit: ExitInfo,
) -> Result<PostRun> {
    pre_run(paths, job_id, kind)?;
    runlog::append(&paths.log_file(job_id), output)?;
    post_run(paths, job_id, kind, exit, "app")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> (tempfile::TempDir, AppPaths) {
        let tmp = tempfile::tempdir().unwrap();
        let p = AppPaths::from_roots(&tmp.path().join("c"), &tmp.path().join("s"));
        p.ensure().unwrap();
        (tmp, p)
    }

    #[test]
    fn too_many_deletes_blocks_the_job() {
        let (_t, p) = paths();
        pre_run(&p, "j", RunKind::Sync).unwrap();
        runlog::append(
            &p.log_file("j"),
            &["2026/12/14 09:00:00 ERROR : Safety abort: too many deletes (>50%, 7 of 9) on Path1 \"/a/\". Run with --force if desired.".into()],
        )
        .unwrap();
        let r = post_run(&p, "j", RunKind::Sync, ExitInfo::Exited(1), "systemd").unwrap();
        assert_eq!(r.record.outcome, Outcome::Failed);
        assert_eq!(r.newly_blocked, Some(BlockReason::TooManyDeletes));
        let store = StateStore::new(&p);
        assert_eq!(
            store.blocked("j").unwrap().reason,
            BlockReason::TooManyDeletes
        );
        assert_eq!(store.load("j").consecutive_failures, 1);
        assert!(store.load("j").current_run_started.is_none());

        // A successful forced run clears the block.
        pre_run(&p, "j", RunKind::Force).unwrap();
        runlog::append(
            &p.log_file("j"),
            &["2026/12/14 09:05:00 INFO  : Bisync successful".into()],
        )
        .unwrap();
        let r = post_run(&p, "j", RunKind::Force, ExitInfo::Exited(0), "transient").unwrap();
        assert_eq!(r.record.outcome, Outcome::Success);
        assert!(store.blocked("j").is_none());
    }

    #[test]
    fn offline_does_not_block_and_lock_conflicts_are_skips() {
        let (_t, p) = paths();
        pre_run(&p, "j", RunKind::Sync).unwrap();
        runlog::append(
            &p.log_file("j"),
            &[
                "2026/12/14 09:00:00 ERROR : dial tcp: lookup www.googleapis.com: no such host"
                    .into(),
            ],
        )
        .unwrap();
        let r = post_run(&p, "j", RunKind::Sync, ExitInfo::Exited(1), "systemd").unwrap();
        assert!(matches!(r.record.issue, Some(Issue::Offline(_))));
        assert!(StateStore::new(&p).blocked("j").is_none());

        pre_run(&p, "j", RunKind::Sync).unwrap();
        let r = post_run(
            &p,
            "j",
            RunKind::Sync,
            ExitInfo::Exited(LOCKED_EXIT_CODE),
            "systemd",
        )
        .unwrap();
        assert_eq!(r.record.outcome, Outcome::Skipped);
        assert_eq!(
            StateStore::new(&p).load("j").consecutive_failures,
            1,
            "skips do not count as failures"
        );
    }

    #[test]
    fn dry_runs_never_block_or_establish_baseline() {
        let (_t, p) = paths();
        let out = vec![
            "<3>ERROR : Bisync critical error: filters file has changed (must run --resync): /x"
                .to_string(),
        ];
        let r = record_app_run(&p, "j", RunKind::DryRun, &out, ExitInfo::Exited(2)).unwrap();
        assert_eq!(r.record.outcome, Outcome::Failed);
        assert!(r.newly_blocked.is_none());
        assert!(StateStore::new(&p).blocked("j").is_none());
        let log = std::fs::read_to_string(p.log_file("j")).unwrap();
        assert!(log.contains("run START kind=dry-run"));
        assert!(log.contains("run END kind=dry-run result=failed"));
    }

    #[test]
    fn exec_condition_skip_detection() {
        std::env::set_var("SERVICE_RESULT", "exec-condition");
        assert!(skipped_by_condition());
        std::env::set_var("SERVICE_RESULT", "exit-code");
        assert!(!skipped_by_condition());
        std::env::remove_var("SERVICE_RESULT");
        assert!(!skipped_by_condition());
    }

    #[test]
    fn exit_info_from_env_values() {
        std::env::set_var("EXIT_CODE", "exited");
        std::env::set_var("EXIT_STATUS", "2");
        assert_eq!(ExitInfo::from_systemd_env(), ExitInfo::Exited(2));
        std::env::set_var("EXIT_CODE", "killed");
        std::env::set_var("EXIT_STATUS", "TERM");
        assert_eq!(
            ExitInfo::from_systemd_env(),
            ExitInfo::Signaled("TERM".into())
        );
        std::env::remove_var("EXIT_CODE");
        std::env::remove_var("EXIT_STATUS");
    }
}
