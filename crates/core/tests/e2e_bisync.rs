//! End-to-end test against the real rclone binary: two local folders stand in for
//! the local side and Google Drive (via an `alias` remote defined in the
//! environment). Exercises the whole job lifecycle the app drives: check files,
//! reviewed resync, normal sync, the too-many-deletes block and forced recovery,
//! and the filters-changed block.
//!
//! Skipped when rclone is not installed.

use std::fs;
use std::path::Path;
use std::process::Command;

use gdrive_sync_core::config::{AppConfig, Job};
use gdrive_sync_core::filters::FilterRule;
use gdrive_sync_core::hooks::{self, ExitInfo};
use gdrive_sync_core::rclone::{locked_bisync_argv, ArgOptions, RunKind};
use gdrive_sync_core::remote;
use gdrive_sync_core::runlog::{planned_changes, Issue};
use gdrive_sync_core::state::{BlockReason, Outcome, StateStore};
use gdrive_sync_core::units::UnitManager;
use gdrive_sync_core::AppPaths;

fn have_rclone() -> bool {
    Path::new("/usr/bin/rclone").exists()
}

/// Run a dry run the way the app does and return (exit code, output lines).
fn dry_run(
    cfg: &AppConfig,
    job: &Job,
    paths: &AppPaths,
    kind: RunKind,
    workdir: &Path,
) -> (Option<i32>, Vec<String>) {
    let mut argv = locked_bisync_argv(cfg, job, paths, kind, &ArgOptions::default()).unwrap();
    argv.push(format!("--workdir={}", workdir.display()));
    let out = Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect();
    lines.extend(
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .map(String::from),
    );
    (out.status.code(), lines)
}

#[test]
fn full_job_lifecycle_with_real_rclone() {
    if !have_rclone() {
        eprintln!("rclone not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("local");
    let drive = tmp.path().join("drive");
    let workdir = tmp.path().join("workdir");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&drive).unwrap();
    for i in 0..10 {
        fs::write(local.join(format!("doc{i}.txt")), format!("content {i}")).unwrap();
    }
    fs::create_dir_all(local.join("cache")).unwrap();
    fs::write(local.join("cache/blob.bin"), "big").unwrap();
    fs::write(drive.join("from-drive.txt"), "hello").unwrap();
    // The same file on both sides, newer on the drive: the resync must not let the
    // older local copy win.
    fs::write(local.join("report.txt"), "old local version").unwrap();
    let a_week_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7 * 86400);
    fs::File::options()
        .write(true)
        .open(local.join("report.txt"))
        .unwrap()
        .set_modified(a_week_ago)
        .unwrap();
    fs::write(drive.join("report.txt"), "newer drive version").unwrap();

    // An alias remote so "e2e:" points at the drive folder; the env var survives into
    // the rclone children. Also isolate rclone's config and the bisync workdir.
    std::env::set_var("RCLONE_CONFIG", tmp.path().join("rclone.conf"));
    std::env::set_var("RCLONE_CONFIG_E2E_TYPE", "alias");
    std::env::set_var("RCLONE_CONFIG_E2E_REMOTE", &drive);
    std::env::set_var("RCLONE_BISYNC_WORKDIR", &workdir);

    let paths = AppPaths::from_roots(&tmp.path().join("config"), &tmp.path().join("state"));
    paths.ensure().unwrap();
    let mut cfg = AppConfig::default();
    cfg.settings.rc_enabled = false;
    let mut job = Job {
        id: "e2e".into(),
        remote: "e2e".into(),
        remote_path: String::new(),
        local_path: local.clone(),
        extra_flags: format!("--workdir={}", workdir.display()),
        rules: vec![FilterRule::exclude_folder("cache")],
        ..Job::default()
    };
    // --workdir is reserved for users; the test passes it through extra flags on purpose.
    cfg.jobs.push(job.clone());
    let units = UnitManager {
        paths: &paths,
        exe: Path::new("/bin/true"),
    };
    units.write_job_files(&cfg, &job).unwrap();
    let store = StateStore::new(&paths);
    store
        .block("e2e", BlockReason::NeedsBaseline, "new job")
        .unwrap();

    // Step 2: check files on both sides.
    remote::ensure_check_files(&cfg, &job).unwrap();
    assert!(local.join("RCLONE_TEST").exists());
    assert!(drive.join("RCLONE_TEST").exists());

    // Step 3: reviewed dry-run resync lists the planned copies and changes nothing.
    let (code, out) = dry_run(&cfg, &job, &paths, RunKind::ResyncDryRun, &workdir);
    assert_eq!(code, Some(0), "{out:#?}");
    let plan = planned_changes(&out.join("\n"));
    assert!(
        plan.iter().any(|c| c.path.contains("doc3.txt")),
        "{plan:#?}"
    );
    assert!(
        !plan.iter().any(|c| c.path.contains("blob.bin")),
        "excluded folder must not be planned"
    );
    assert!(!drive.join("doc3.txt").exists());
    hooks::record_app_run(
        &paths,
        "e2e",
        RunKind::ResyncDryRun,
        &out,
        ExitInfo::Exited(0),
    )
    .unwrap();
    assert!(
        store.blocked("e2e").is_some(),
        "a dry run never lifts the block"
    );

    // Step 4: the confirmed resync, run as the transient unit would.
    let r = hooks::run_in_foreground(&paths, &cfg, "e2e", RunKind::Resync).unwrap();
    assert_eq!(r.record.outcome, Outcome::Success, "{:?}", r.record.issue);
    assert!(store.blocked("e2e").is_none());
    assert!(store.load("e2e").baseline_established);
    assert!(drive.join("doc3.txt").exists());
    assert!(local.join("from-drive.txt").exists());
    assert!(!drive.join("cache").exists(), "excluded folder stays local");
    // Newer wins: both sides now hold the drive's newer version, and the replaced
    // local copy is in the backup folder, not lost.
    assert_eq!(
        fs::read_to_string(drive.join("report.txt")).unwrap(),
        "newer drive version"
    );
    assert_eq!(
        fs::read_to_string(local.join("report.txt")).unwrap(),
        "newer drive version"
    );
    let backups: Vec<_> = fs::read_dir(paths.state_dir.join("backups/e2e"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        fs::read_to_string(backups[0].path().join("report.txt")).unwrap(),
        "old local version"
    );

    // A normal sync propagates a change from the "drive" side.
    fs::write(drive.join("from-drive.txt"), "changed on drive").unwrap();
    let r = hooks::run_in_foreground(&paths, &cfg, "e2e", RunKind::Sync).unwrap();
    assert_eq!(r.record.outcome, Outcome::Success, "{:?}", r.record.issue);
    assert_eq!(
        fs::read_to_string(local.join("from-drive.txt")).unwrap(),
        "changed on drive"
    );

    // Deleting most files trips --max-delete; the job gets blocked.
    for i in 0..8 {
        fs::remove_file(local.join(format!("doc{i}.txt"))).unwrap();
    }
    let r = hooks::run_in_foreground(&paths, &cfg, "e2e", RunKind::Sync).unwrap();
    assert!(
        matches!(r.record.issue, Some(Issue::TooManyDeletes(_))),
        "{:?}",
        r.record.issue
    );
    assert_eq!(r.newly_blocked, Some(BlockReason::TooManyDeletes));
    assert!(
        drive.join("doc0.txt").exists(),
        "nothing deleted on the drive side"
    );

    // Reviewing a forced dry run shows the deletions; forcing applies them and unblocks.
    let (code, out) = dry_run(&cfg, &job, &paths, RunKind::ForceDryRun, &workdir);
    assert_eq!(code, Some(0), "{out:#?}");
    let plan = planned_changes(&out.join("\n"));
    assert_eq!(
        plan.iter().filter(|c| c.action.is_delete()).count(),
        8,
        "{plan:#?}"
    );
    let r = hooks::run_in_foreground(&paths, &cfg, "e2e", RunKind::Force).unwrap();
    assert_eq!(r.record.outcome, Outcome::Success, "{:?}", r.record.issue);
    assert!(store.blocked("e2e").is_none());
    assert!(!drive.join("doc0.txt").exists());

    // Changing filters makes bisync demand a resync; the hook blocks the job.
    job.rules.push(FilterRule::exclude_file("doc9.txt"));
    cfg.jobs[0] = job.clone();
    units.write_job_files(&cfg, &job).unwrap();
    let r = hooks::run_in_foreground(&paths, &cfg, "e2e", RunKind::Sync).unwrap();
    assert!(
        matches!(r.record.issue, Some(Issue::FiltersChanged(_))),
        "{:?}",
        r.record.issue
    );
    assert_eq!(
        store.blocked("e2e").unwrap().reason,
        BlockReason::FiltersChanged
    );
    let r = hooks::run_in_foreground(&paths, &cfg, "e2e", RunKind::Resync).unwrap();
    assert_eq!(r.record.outcome, Outcome::Success);
    assert!(store.blocked("e2e").is_none());

    // Removing a check file fails the access check and blocks.
    fs::remove_file(drive.join("RCLONE_TEST")).unwrap();
    let r = hooks::run_in_foreground(&paths, &cfg, "e2e", RunKind::Sync).unwrap();
    assert!(
        matches!(r.record.issue, Some(Issue::AccessCheckFailed(_))),
        "{:?}",
        r.record.issue
    );
    assert_eq!(
        store.blocked("e2e").unwrap().reason,
        BlockReason::AccessCheckFailed
    );

    let state = store.load("e2e");
    assert!(state.history.len() >= 8);
    let log = fs::read_to_string(paths.log_file("e2e")).unwrap();
    assert!(log.contains("run START kind=resync"));
    assert!(log.contains("run END kind=force result=success"));
}
