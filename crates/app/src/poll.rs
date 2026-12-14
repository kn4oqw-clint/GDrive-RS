//! Gathers observations for every job. Runs on a worker thread (it shells out to
//! systemctl and talks HTTP to the RC servers), and returns plain data to the UI.

use std::collections::HashMap;

use chrono::{Local, TimeZone};
use gdrive_sync_core::rc::RcClient;
use gdrive_sync_core::runlog;
use gdrive_sync_core::state::StateStore;
use gdrive_sync_core::status::Observation;
use gdrive_sync_core::units::{
    list_timers, manual_unit_name, service_name, show_units, timer_name,
};
use gdrive_sync_core::{AppConfig, AppPaths};

#[derive(Debug, Default)]
pub struct PollResult {
    pub observations: HashMap<String, Observation>,
    /// systemctl itself failed (no user manager?); shown once in the UI.
    pub error: Option<String>,
}

pub fn poll(cfg: &AppConfig, paths: &AppPaths) -> PollResult {
    let mut result = PollResult::default();
    let store = StateStore::new(paths);
    let units: Vec<String> = cfg
        .jobs
        .iter()
        .flat_map(|j| {
            [
                service_name(&j.id),
                timer_name(&j.id),
                manual_unit_name(&j.id),
            ]
        })
        .collect();
    let mut props = match show_units(&units) {
        Ok(p) => p,
        Err(e) => {
            result.error = Some(e.to_string());
            HashMap::new()
        }
    };
    // list-timers JSON needs systemd >= 250; older systems simply show no next run.
    let timers = list_timers().unwrap_or_default();

    for job in &cfg.jobs {
        let mut obs = Observation {
            service: props.remove(&service_name(&job.id)),
            manual: props
                .remove(&manual_unit_name(&job.id))
                .filter(|p| p.loaded()),
            timer: props.remove(&timer_name(&job.id)),
            timer_next: timers
                .get(&timer_name(&job.id))
                .and_then(|t| t.next)
                .and_then(|us| Local.timestamp_micros(us as i64).single()),
            state: store.load(&job.id),
            block: store.blocked(&job.id),
            paused: store.is_paused(&job.id),
            ..Default::default()
        };
        let running = obs
            .service
            .as_ref()
            .is_some_and(|s| s.is_running() && s.get("SubState") != "auto-restart")
            || obs.manual.as_ref().is_some_and(|m| m.is_running());
        if running {
            if cfg.settings.rc_enabled {
                let rc = RcClient::new(cfg.rc_port(job));
                match rc.stats() {
                    Ok(s) => {
                        obs.stats = Some(s);
                        obs.transferred = rc
                            .transferred()
                            .unwrap_or_default()
                            .into_iter()
                            .take(50)
                            .collect();
                    }
                    Err(e) => obs.rc_error = Some(e.to_string()),
                }
            }
            if obs.stats.is_none() {
                // Fallback when RC is off or not up yet: show the newest log lines.
                let text =
                    runlog::read_tail(&paths.log_file(&job.id), 16 * 1024).unwrap_or_default();
                obs.log_tail = runlog::last_run_lines(&text)
                    .iter()
                    .rev()
                    .take(8)
                    .rev()
                    .map(|s| s.to_string())
                    .collect();
            }
        }
        result.observations.insert(job.id.clone(), obs);
    }
    result
}
