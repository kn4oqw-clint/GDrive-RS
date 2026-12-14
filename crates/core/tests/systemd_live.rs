//! Live test against the real systemd user manager. Opt-in because it installs
//! (and afterwards removes) a throwaway job in `$XDG_RUNTIME_DIR/systemd/user`,
//! which systemd loads but which is wiped at logout:
//!
//! ```sh
//! cargo build -p rclone-gdrive-manager
//! RCGM_EXE=$PWD/target/debug/rclone-gdrive-manager cargo test -p gdrive-sync-core --test systemd_live -- --ignored --nocapture
//! ```
//!
//! It checks: the pause/blocked conditions skip runs, a reviewed resync runs in a
//! transient unit via `systemd-run` and lifts the block, the service runs bisync
//! with the hooks recording the outcome, and the RC server reports live transfers.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gdrive_sync_core::config::{AppConfig, Job};
use gdrive_sync_core::rc::RcClient;
use gdrive_sync_core::rclone::RunKind;
use gdrive_sync_core::state::{BlockReason, Outcome, StateStore};
use gdrive_sync_core::units::{
    list_timers, manual_unit_name, service_name, show_units, systemctl, timer_name, UnitManager,
};
use gdrive_sync_core::{remote, AppPaths};

const JOB: &str = "claude-live-test";

fn wait_until(what: &str, max: Duration, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < max {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timed out waiting for {what}");
}

fn unit_active(unit: &str) -> bool {
    show_units(&[unit.to_string()])
        .ok()
        .and_then(|m| m.get(unit).cloned())
        .is_some_and(|p| p.is_running())
}

#[test]
#[ignore = "touches the real systemd user manager; see module docs"]
fn systemd_end_to_end() {
    let exe = PathBuf::from(
        std::env::var("RCGM_EXE").expect("set RCGM_EXE to the built rclone-gdrive-manager binary"),
    );
    let runtime = PathBuf::from(std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR"));
    let tmp = tempfile::tempdir().unwrap();
    // Units land in $XDG_RUNTIME_DIR/systemd/user (searched by systemd, never persisted).
    let paths = AppPaths::from_roots(&runtime, &tmp.path().join("state"));
    paths.ensure().unwrap();
    let local = tmp.path().join("local");
    let drive = tmp.path().join("drive");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&drive).unwrap();
    fs::write(local.join("hello.txt"), "hi").unwrap();
    let rclone_conf = tmp.path().join("rclone.conf");
    fs::write(
        &rclone_conf,
        format!("[livetest]\ntype = alias\nremote = {}\n", drive.display()),
    )
    .unwrap();

    let mut cfg = AppConfig::default();
    cfg.settings.rclone_config = Some(rclone_conf);
    cfg.settings.rc_base_port = 5690;
    let job = Job {
        id: JOB.into(),
        remote: "livetest".into(),
        local_path: local.clone(),
        start_on_login: false,
        extra_flags: format!("--workdir={}", tmp.path().join("workdir").display()),
        ..Job::default()
    };
    cfg.jobs.push(job.clone());
    cfg.save(&paths).unwrap();

    let units = UnitManager {
        paths: &paths,
        exe: &exe,
    };
    let store = StateStore::new(&paths);
    let cleanup = || {
        let _ = units.remove_job(JOB);
        let _ = fs::remove_dir_all(&paths.config_dir);
    };

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        remote::ensure_check_files(&cfg, &job).unwrap();
        units.write_job_files(&cfg, &job).unwrap();
        systemctl(&["daemon-reload"]).unwrap();
        store
            .block(JOB, BlockReason::NeedsBaseline, "test")
            .unwrap();

        // 1. Blocked: ExecCondition skips the run without failing it, and the timer
        //    stays scheduled afterwards (OnUnitActiveSec needs the skipped activation).
        units.start_sync(JOB).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let props = show_units(&[service_name(JOB)]).unwrap();
        let svc = &props[&service_name(JOB)];
        assert!(!svc.is_failed(), "a skipped run is not a failure: {svc:?}");
        assert!(
            store.load(JOB).history.is_empty(),
            "skipped before the pre-run hook"
        );
        assert!(
            !paths.log_file(JOB).exists()
                || !fs::read_to_string(paths.log_file(JOB))
                    .unwrap()
                    .contains("run START")
        );
        systemctl(&["start", &timer_name(JOB)]).unwrap();
        units.start_sync(JOB).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let timers = list_timers().unwrap();
        assert!(
            timers.get(&timer_name(JOB)).and_then(|t| t.next).is_some(),
            "timer must stay scheduled while blocked: {timers:?}"
        );
        systemctl(&["stop", &timer_name(JOB)]).unwrap();

        // 2. Reviewed resync in a transient unit lifts the block.
        units.start_transient(&job, RunKind::Resync).unwrap();
        wait_until("transient resync to start", Duration::from_secs(10), || {
            unit_active(&manual_unit_name(JOB)) || !store.load(JOB).history.is_empty()
        });
        wait_until(
            "transient resync to finish",
            Duration::from_secs(60),
            || !store.load(JOB).history.is_empty(),
        );
        let st = store.load(JOB);
        let rec = st.last_run().unwrap();
        assert_eq!(
            (rec.kind, rec.outcome, rec.origin.as_str()),
            (RunKind::Resync, Outcome::Success, "transient"),
            "{rec:?}"
        );
        assert!(st.baseline_established);
        assert!(store.blocked(JOB).is_none());
        assert!(drive.join("hello.txt").exists());

        // 3. A real service run with a slow transfer: RC reports it live, hooks record it.
        fs::write(local.join("big.bin"), vec![7u8; 3 * 1024 * 1024]).unwrap();
        let mut slow = job.clone();
        slow.bwlimit = Some("600k".into());
        cfg.jobs[0] = slow.clone();
        units.write_job_files(&cfg, &slow).unwrap();
        systemctl(&["daemon-reload"]).unwrap();
        units.start_sync(JOB).unwrap();
        let rc = RcClient::new(cfg.rc_port(&slow));
        let mut saw_transfer = false;
        wait_until("live RC transfer", Duration::from_secs(30), || {
            if let Ok(s) = rc.stats() {
                saw_transfer |= s.transferring.iter().any(|t| t.name == "big.bin");
            }
            saw_transfer
        });
        wait_until("service run to finish", Duration::from_secs(60), || {
            !unit_active(&service_name(JOB)) && store.load(JOB).history.len() == 2
        });
        let rec = store.load(JOB).last_run().cloned().unwrap();
        assert_eq!(
            (rec.kind, rec.outcome, rec.origin.as_str()),
            (RunKind::Sync, Outcome::Success, "systemd"),
            "{rec:?}"
        );
        assert_eq!(
            fs::metadata(drive.join("big.bin")).unwrap().len(),
            3 * 1024 * 1024
        );

        // 4. Paused: skipped by systemd, nothing recorded.
        store.set_paused(JOB, true).unwrap();
        units.start_sync(JOB).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(store.load(JOB).history.len(), 2);
        let log = fs::read_to_string(paths.log_file(JOB)).unwrap();
        assert!(log.contains("run END kind=sync result=success"));
    }));
    cleanup();
    assert!(!paths.unit_dir.join(service_name(JOB)).exists());
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
