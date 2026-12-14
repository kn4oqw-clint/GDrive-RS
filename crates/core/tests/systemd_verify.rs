//! Runs `systemd-analyze verify` on generated units so syntax or semantic mistakes
//! in the templates fail the build. Skipped when systemd-analyze is unavailable.

use std::path::{Path, PathBuf};
use std::process::Command;

use gdrive_sync_core::config::{AppConfig, Job};
use gdrive_sync_core::units::{render_service, render_timer, service_name, timer_name};
use gdrive_sync_core::AppPaths;

#[test]
fn generated_units_pass_systemd_analyze_verify() {
    if !Path::new("/usr/bin/systemd-analyze").exists() || !Path::new("/usr/bin/rclone").exists() {
        eprintln!("systemd-analyze or rclone missing; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_roots(
        &tmp.path().join("config"),
        &tmp.path().join("state with space"),
    );
    paths.ensure().unwrap();
    let job = Job {
        id: "verify-me".into(),
        display_name: "Verify 100% of $HOME".into(),
        remote: "gdrive".into(),
        remote_path: "Some Folder".into(),
        local_path: PathBuf::from("/home/u/Some Folder"),
        bwlimit: Some("08:00,512k".into()),
        extra_flags: "--drive-chunk-size 64M".into(),
        ..Job::default()
    };
    let mut cfg = AppConfig::default();
    cfg.jobs.push(job.clone());
    let svc = render_service(&cfg, &job, &paths, Path::new("/bin/true")).unwrap();
    let svc_path = paths.unit_dir.join(service_name(&job.id));
    let timer_path = paths.unit_dir.join(timer_name(&job.id));
    std::fs::write(&svc_path, svc).unwrap();
    std::fs::write(&timer_path, render_timer(&job)).unwrap();

    let out = Command::new("systemd-analyze")
        .args(["verify", "--user", "--man=no"])
        .arg(&svc_path)
        .arg(&timer_path)
        .env(
            "SYSTEMD_UNIT_PATH",
            format!("{}:", paths.unit_dir.display()),
        )
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Containers and CI runners without a user session cannot start the verifier's
    // user manager at all; that says nothing about our units, so skip there.
    if stderr.contains("Failed to initialize manager") {
        eprintln!("systemd-analyze cannot run without a user session here; skipping:\n{stderr}");
        return;
    }
    // Only complain about our units; the user's other units are not our concern.
    let ours: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("rclone-gdrive-verify-me"))
        .collect();
    assert!(
        out.status.success() && ours.is_empty(),
        "systemd-analyze verify reported:\n{stderr}"
    );
}
