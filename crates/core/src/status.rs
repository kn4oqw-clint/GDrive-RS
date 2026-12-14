//! Turning raw observations (systemd unit state, job state, markers, RC stats) into a
//! per-job status for the UI and tray, plus the watchdog that raises alerts.
//!
//! This is pure logic with no I/O so it can be tested without systemd or GTK; the
//! poller in the app gathers [`Observation`]s and feeds them to [`Watchdog::evaluate`].

use std::collections::HashMap;

use chrono::{DateTime, Duration, Local};

use crate::config::{GlobalSettings, Job};
use crate::rc::{Stats, TransferredItem};
use crate::rclone::RunKind;
use crate::runlog::Issue;
use crate::state::{Block, BlockReason, JobState, Outcome};
use crate::units::UnitProps;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobStatus {
    Idle,
    Syncing,
    Paused,
    Offline,
    /// Waiting for systemd to retry after a failure.
    Retrying,
    Error,
    AuthExpired,
    /// Automatic runs stopped until the user reviews (critical error, deletes, filters).
    Blocked,
    /// Google's daily upload limit: waiting for it to reset. Not an error.
    UploadLimit,
}

impl JobStatus {
    pub fn label(self) -> &'static str {
        match self {
            JobStatus::Idle => "Idle",
            JobStatus::Syncing => "Syncing",
            JobStatus::Paused => "Paused",
            JobStatus::Offline => "Offline",
            JobStatus::Retrying => "Retrying",
            JobStatus::Error => "Error",
            JobStatus::AuthExpired => "Authorization expired",
            JobStatus::Blocked => "Needs review",
            JobStatus::UploadLimit => "Paused until tomorrow",
        }
    }

    /// Freedesktop icon name for lists and the dashboard.
    pub fn icon_name(self) -> &'static str {
        match self {
            JobStatus::Idle => "emblem-ok-symbolic",
            JobStatus::Syncing => "emblem-synchronizing-symbolic",
            JobStatus::Paused => "media-playback-pause-symbolic",
            JobStatus::Offline => "network-offline-symbolic",
            JobStatus::Retrying => "view-refresh-symbolic",
            JobStatus::Error => "dialog-error-symbolic",
            JobStatus::AuthExpired => "dialog-password-symbolic",
            JobStatus::Blocked => "dialog-warning-symbolic",
            JobStatus::UploadLimit => "media-playback-pause-symbolic",
        }
    }

    pub fn is_problem(self) -> bool {
        matches!(
            self,
            JobStatus::Error | JobStatus::AuthExpired | JobStatus::Blocked
        )
    }
}

/// Tray-level summary of all jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverallStatus {
    Idle,
    Syncing,
    Error,
    Paused,
    Empty,
}

pub fn overall(statuses: &[JobStatus]) -> OverallStatus {
    if statuses.is_empty() {
        OverallStatus::Empty
    } else if statuses.iter().any(|s| s.is_problem()) {
        OverallStatus::Error
    } else if statuses.contains(&JobStatus::Syncing) {
        OverallStatus::Syncing
    } else if statuses.iter().all(|s| *s == JobStatus::Paused) {
        OverallStatus::Paused
    } else {
        OverallStatus::Idle
    }
}

/// Everything the poller observed about one job.
#[derive(Debug, Clone, Default)]
pub struct Observation {
    pub service: Option<UnitProps>,
    pub manual: Option<UnitProps>,
    pub timer: Option<UnitProps>,
    pub timer_next: Option<DateTime<Local>>,
    pub state: JobState,
    pub block: Option<Block>,
    pub paused: bool,
    pub stats: Option<Stats>,
    pub transferred: Vec<TransferredItem>,
    pub rc_error: Option<String>,
    /// Last lines of the log, used when RC is unavailable during a run.
    pub log_tail: Vec<String>,
}

/// What the dashboard shows for one job.
#[derive(Debug, Clone)]
pub struct JobView {
    pub job_id: String,
    pub status: JobStatus,
    pub headline: String,
    pub detail: String,
    pub running: bool,
    pub stalled: bool,
    pub next_run: Option<DateTime<Local>>,
    pub last_success: Option<DateTime<Local>>,
    pub timer_enabled: bool,
    pub block: Option<Block>,
    pub stats: Option<Stats>,
    pub transferred: Vec<TransferredItem>,
    pub log_tail: Vec<String>,
    pub errors: i64,
    pub state: JobState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alert {
    /// Failed `failure_notify_threshold` times in a row, or overdue.
    ProlongedFailure {
        job_id: String,
        message: String,
    },
    Blocked {
        job_id: String,
        message: String,
    },
    AuthExpired {
        job_id: String,
        message: String,
    },
    Stalled {
        job_id: String,
        minutes: u32,
    },
    LargeSync {
        job_id: String,
        files: u32,
    },
    Recovered {
        job_id: String,
    },
}

/// RC progress fingerprint and when it last changed.
type Progress = ((i64, i64, i64, i64), DateTime<Local>);

#[derive(Debug, Default)]
struct Memory {
    history_len: usize,
    last_finished: Option<DateTime<Local>>,
    blocked: bool,
    auth_alerted: bool,
    failure_alerted: bool,
    overdue_alerted: bool,
    progress: Option<Progress>,
    stall_alerted: bool,
    initialized: bool,
}

/// Tracks per-job history across polls to raise each alert once per episode.
#[derive(Debug, Default)]
pub struct Watchdog {
    mem: HashMap<String, Memory>,
}

impl Watchdog {
    pub fn forget(&mut self, job_id: &str) {
        self.mem.remove(job_id);
    }

    pub fn evaluate(
        &mut self,
        job: &Job,
        settings: &GlobalSettings,
        obs: Observation,
        now: DateTime<Local>,
    ) -> (JobView, Vec<Alert>) {
        let mem = self.mem.entry(job.id.clone()).or_default();
        let mut alerts = Vec::new();
        let id = job.id.clone();

        let service_running = obs.service.as_ref().is_some_and(UnitProps::is_running)
            && obs.service.as_ref().map(|s| s.get("SubState")) != Some("auto-restart");
        let manual_running = obs.manual.as_ref().is_some_and(UnitProps::is_running);
        let running = service_running || manual_running;
        let retry_wait = obs
            .service
            .as_ref()
            .is_some_and(|s| s.get("SubState") == "auto-restart");
        let timer_enabled = obs
            .timer
            .as_ref()
            .is_some_and(|t| t.get("ActiveState") == "active");

        // New finished runs since the last poll.
        let st = &obs.state;
        let newest_finished = st.last_run().map(|r| r.finished);
        let new_runs: Vec<_> = if mem.initialized && newest_finished != mem.last_finished {
            st.history
                .iter()
                .filter(|r| mem.last_finished.is_none_or(|t| r.finished > t))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        mem.history_len = st.history.len();
        mem.last_finished = newest_finished;

        for r in new_runs.iter().filter(|r| !r.kind.is_dry_run()) {
            match r.outcome {
                Outcome::Success => {
                    if mem.failure_alerted || mem.overdue_alerted {
                        alerts.push(Alert::Recovered { job_id: id.clone() });
                    }
                    mem.failure_alerted = false;
                    mem.overdue_alerted = false;
                    mem.auth_alerted = false;
                    if settings.notify_large_sync
                        && r.copies + r.deletes >= settings.large_sync_threshold_files
                    {
                        alerts.push(Alert::LargeSync {
                            job_id: id.clone(),
                            files: r.copies + r.deletes,
                        });
                    }
                }
                Outcome::Failed => {
                    if let Some(Issue::AuthExpired(m)) = &r.issue {
                        if !mem.auth_alerted {
                            mem.auth_alerted = true;
                            alerts.push(Alert::AuthExpired {
                                job_id: id.clone(),
                                message: m.clone(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        // Prolonged failure: N consecutive failures, or no success for a long time.
        let threshold = settings.failure_notify_threshold.max(1);
        if st.consecutive_failures >= threshold && !mem.failure_alerted && obs.block.is_none() {
            mem.failure_alerted = true;
            alerts.push(Alert::ProlongedFailure {
                job_id: id.clone(),
                message: format!(
                    "{} failed runs in a row. {}",
                    st.consecutive_failures,
                    st.last_error.clone().unwrap_or_default()
                ),
            });
        }
        let overdue_after = Duration::minutes((job.interval_minutes as i64 * 3).max(60));
        let overdue = st.baseline_established
            && !obs.paused
            && obs.block.is_none()
            && timer_enabled
            && st.last_success.is_some_and(|t| now - t > overdue_after);
        if overdue && !mem.overdue_alerted && !mem.failure_alerted {
            mem.overdue_alerted = true;
            alerts.push(Alert::ProlongedFailure {
                job_id: id.clone(),
                message: format!(
                    "No successful sync for over {} minutes.",
                    overdue_after.num_minutes()
                ),
            });
        }

        // Newly blocked (the hook may have blocked it while the app was closed: that
        // is reported once at startup too).
        let blocked_now = obs.block.is_some();
        if blocked_now && !mem.blocked {
            let b = obs.block.as_ref().unwrap();
            alerts.push(Alert::Blocked {
                job_id: id.clone(),
                message: if b.reason == BlockReason::UploadLimit {
                    format!("{}. {}", b.reason.title(), b.reason.advice())
                } else {
                    format!("{}: {}", b.reason.title(), b.message)
                },
            });
        }
        mem.blocked = blocked_now;

        // Stall detection from RC progress counters.
        let mut stalled = false;
        if running {
            if let Some(stats) = &obs.stats {
                let fp = stats.progress_fingerprint();
                match mem.progress {
                    Some((prev, since)) if prev == fp => {
                        let limit = Duration::minutes(settings.stall_timeout_minutes.max(1) as i64);
                        if now - since > limit {
                            stalled = true;
                            if !mem.stall_alerted {
                                mem.stall_alerted = true;
                                alerts.push(Alert::Stalled {
                                    job_id: id.clone(),
                                    minutes: settings.stall_timeout_minutes,
                                });
                            }
                        }
                    }
                    _ => mem.progress = Some((fp, now)),
                }
            }
        } else {
            mem.progress = None;
            mem.stall_alerted = false;
        }
        mem.initialized = true;

        let last_issue = st.last_issue.clone();
        // A run in progress wins over a block: the initial sync and re-baselines run
        // while the job is still blocked (the block lifts when they succeed), and the
        // user should see them working, not "Initial sync not done yet".
        let (status, headline, detail) = if running {
            let headline = match st.current_run_kind {
                Some(RunKind::Resync) if manual_running && !st.baseline_established => {
                    "Syncing: first sync".to_string()
                }
                Some(RunKind::Resync) if manual_running => "Syncing: both sides".to_string(),
                Some(RunKind::Force) if manual_running => "Syncing: forced sync".to_string(),
                _ => "Syncing".to_string(),
            };
            let detail = match &obs.stats {
                Some(s) => format!(
                    "{} of {} files, {}/s",
                    s.transfers,
                    s.total_transfers,
                    crate::rc::human_bytes(s.speed)
                ),
                None => "Scanning and comparing listings...".into(),
            };
            (
                JobStatus::Syncing,
                if stalled {
                    "Stalled: no progress".into()
                } else {
                    headline
                },
                detail,
            )
        } else if let Some(b) = obs
            .block
            .as_ref()
            .filter(|b| b.reason == BlockReason::UploadLimit)
        {
            (
                JobStatus::UploadLimit,
                b.reason.title().to_string(),
                b.reason.advice().to_string(),
            )
        } else if let Some(b) = &obs.block {
            (
                JobStatus::Blocked,
                b.reason.title().to_string(),
                b.message.clone(),
            )
        } else if obs.paused {
            (
                JobStatus::Paused,
                "Paused".into(),
                "Automatic syncing is paused.".into(),
            )
        } else if retry_wait {
            (
                JobStatus::Retrying,
                "Retrying soon".into(),
                st.last_error.clone().unwrap_or_default(),
            )
        } else {
            match (&last_issue, st.consecutive_failures) {
                (Some(Issue::AuthExpired(m)), n) if n > 0 => (
                    JobStatus::AuthExpired,
                    "Google authorization expired".into(),
                    m.clone(),
                ),
                (Some(Issue::Offline(m)), n) if n > 0 => (
                    JobStatus::Offline,
                    "Offline: remote unreachable".into(),
                    m.clone(),
                ),
                (Some(i), n) if n > 0 => (
                    JobStatus::Error,
                    i.title().to_string(),
                    i.message().to_string(),
                ),
                _ => (JobStatus::Idle, "Up to date".into(), String::new()),
            }
        };

        let errors = obs.stats.as_ref().map(|s| s.errors).unwrap_or(0);
        let view = JobView {
            job_id: id,
            status,
            headline,
            detail,
            running,
            stalled,
            next_run: obs.timer_next,
            last_success: st.last_success,
            timer_enabled,
            block: obs.block,
            stats: obs.stats,
            transferred: obs.transferred,
            log_tail: obs.log_tail,
            errors,
            state: obs.state,
        };
        (view, alerts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{BlockReason, RunRecord};

    fn job() -> Job {
        Job {
            id: "j".into(),
            interval_minutes: 15,
            ..Job::default()
        }
    }

    fn props(pairs: &[(&str, &str)]) -> Option<UnitProps> {
        Some(UnitProps(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        ))
    }

    fn failed(at: DateTime<Local>, issue: Issue) -> RunRecord {
        RunRecord {
            kind: RunKind::Sync,
            started: None,
            finished: at,
            outcome: Outcome::Failed,
            exit_code: Some(1),
            issue: Some(issue),
            copies: 0,
            deletes: 0,
            origin: "t".into(),
        }
    }

    #[test]
    fn overall_priorities() {
        assert_eq!(overall(&[]), OverallStatus::Empty);
        assert_eq!(
            overall(&[JobStatus::Idle, JobStatus::Syncing]),
            OverallStatus::Syncing
        );
        assert_eq!(
            overall(&[JobStatus::Syncing, JobStatus::Blocked]),
            OverallStatus::Error
        );
        assert_eq!(
            overall(&[JobStatus::Paused, JobStatus::Paused]),
            OverallStatus::Paused
        );
        assert_eq!(
            overall(&[JobStatus::Paused, JobStatus::Idle]),
            OverallStatus::Idle
        );
    }

    #[test]
    fn running_service_is_syncing() {
        let mut w = Watchdog::default();
        let obs = Observation {
            service: props(&[("ActiveState", "activating"), ("SubState", "start")]),
            ..Default::default()
        };
        let (v, _) = w.evaluate(&job(), &GlobalSettings::default(), obs, Local::now());
        assert_eq!(v.status, JobStatus::Syncing);
        assert!(v.running);
    }

    #[test]
    fn auto_restart_wait_is_retrying_not_running() {
        let mut w = Watchdog::default();
        let mut state = JobState::default();
        state.record(failed(Local::now(), Issue::Other("boom".into())));
        let obs = Observation {
            service: props(&[("ActiveState", "activating"), ("SubState", "auto-restart")]),
            state,
            ..Default::default()
        };
        let (v, _) = w.evaluate(&job(), &GlobalSettings::default(), obs, Local::now());
        assert_eq!(v.status, JobStatus::Retrying);
        assert!(!v.running);
    }

    #[test]
    fn running_initial_sync_shows_synchronizing_not_the_block() {
        let mut w = Watchdog::default();
        let block = Block {
            reason: BlockReason::NeedsBaseline,
            message: "New job".into(),
            since: Local::now(),
        };
        let state = JobState {
            current_run_kind: Some(RunKind::Resync),
            ..Default::default()
        };
        let obs = Observation {
            manual: props(&[
                ("ActiveState", "active"),
                ("SubState", "running"),
                ("LoadState", "loaded"),
            ]),
            block: Some(block),
            state,
            ..Default::default()
        };
        let (v, _) = w.evaluate(&job(), &GlobalSettings::default(), obs, Local::now());
        assert_eq!(v.status, JobStatus::Syncing);
        assert_eq!(v.headline, "Syncing: first sync");
        assert!(
            v.block.is_some(),
            "the block is kept so the dashboard can still show it later"
        );
    }

    #[test]
    fn blocked_wins_and_alerts_once() {
        let mut w = Watchdog::default();
        let block = Block {
            reason: BlockReason::TooManyDeletes,
            message: "7 of 9".into(),
            since: Local::now(),
        };
        let obs = || Observation {
            block: Some(block.clone()),
            ..Default::default()
        };
        let (v, a) = w.evaluate(&job(), &GlobalSettings::default(), obs(), Local::now());
        assert_eq!(v.status, JobStatus::Blocked);
        assert_eq!(a.len(), 1);
        assert!(matches!(&a[0], Alert::Blocked { message, .. } if message.contains("7 of 9")));
        let (_, a) = w.evaluate(&job(), &GlobalSettings::default(), obs(), Local::now());
        assert!(a.is_empty());
    }

    #[test]
    fn upload_limit_shows_as_paused_until_tomorrow() {
        let mut w = Watchdog::default();
        let obs = Observation {
            block: Some(Block {
                reason: BlockReason::UploadLimit,
                message: "googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded"
                    .into(),
                since: Local::now(),
            }),
            ..Default::default()
        };
        let (v, a) = w.evaluate(&job(), &GlobalSettings::default(), obs, Local::now());
        assert_eq!(v.status, JobStatus::UploadLimit);
        assert!(!v.status.is_problem());
        assert!(v.headline.starts_with("Paused until tomorrow"));
        assert!(
            !v.detail.contains("googleapi"),
            "raw error stays in the log"
        );
        assert!(
            matches!(&a[..], [Alert::Blocked { message, .. }] if message.starts_with("Paused until tomorrow"))
        );
        assert_eq!(
            crate::preview::display_state(Some(&v), false),
            crate::preview::DisplayState::UploadLimit
        );
        assert_eq!(
            BlockReason::UploadLimit.recovery_kind(),
            RunKind::ResyncDryRun
        );
    }

    #[test]
    fn prolonged_failure_after_threshold_then_recovery() {
        let mut w = Watchdog::default();
        let s = GlobalSettings::default();
        let now = Local::now();
        let mut state = JobState::default();
        let (_, a) = w.evaluate(
            &job(),
            &s,
            Observation {
                state: state.clone(),
                ..Default::default()
            },
            now,
        );
        assert!(a.is_empty());
        for i in 0..3 {
            state.record(failed(
                now + Duration::seconds(i),
                Issue::Offline("no such host".into()),
            ));
        }
        let (v, a) = w.evaluate(
            &job(),
            &s,
            Observation {
                state: state.clone(),
                ..Default::default()
            },
            now,
        );
        assert_eq!(v.status, JobStatus::Offline);
        assert!(matches!(&a[..], [Alert::ProlongedFailure { .. }]));
        let (_, a) = w.evaluate(
            &job(),
            &s,
            Observation {
                state: state.clone(),
                ..Default::default()
            },
            now,
        );
        assert!(a.is_empty(), "alert once per episode");
        state.record(RunRecord {
            outcome: Outcome::Success,
            issue: None,
            finished: now + Duration::seconds(10),
            ..failed(now, Issue::Other(String::new()))
        });
        let (v, a) = w.evaluate(
            &job(),
            &s,
            Observation {
                state,
                ..Default::default()
            },
            now,
        );
        assert_eq!(v.status, JobStatus::Idle);
        assert_eq!(a, vec![Alert::Recovered { job_id: "j".into() }]);
    }

    #[test]
    fn auth_expiry_alerts_once() {
        let mut w = Watchdog::default();
        let s = GlobalSettings::default();
        let now = Local::now();
        let mut state = JobState::default();
        w.evaluate(&job(), &s, Observation::default(), now);
        state.record(failed(now, Issue::AuthExpired("invalid_grant".into())));
        let (v, a) = w.evaluate(
            &job(),
            &s,
            Observation {
                state: state.clone(),
                ..Default::default()
            },
            now,
        );
        assert_eq!(v.status, JobStatus::AuthExpired);
        assert!(matches!(&a[..], [Alert::AuthExpired { .. }]));
        state.record(failed(
            now + Duration::seconds(1),
            Issue::AuthExpired("invalid_grant".into()),
        ));
        let (_, a) = w.evaluate(
            &job(),
            &s,
            Observation {
                state,
                ..Default::default()
            },
            now,
        );
        assert!(a.is_empty());
    }

    #[test]
    fn stall_detection_from_rc_counters() {
        let mut w = Watchdog::default();
        let s = GlobalSettings {
            stall_timeout_minutes: 5,
            ..Default::default()
        };
        let t0 = Local::now();
        let running = || props(&[("ActiveState", "activating"), ("SubState", "start")]);
        let stats = Stats {
            bytes: 100,
            ..Default::default()
        };
        let obs = |st: &Stats| Observation {
            service: running(),
            stats: Some(st.clone()),
            ..Default::default()
        };
        let (v, a) = w.evaluate(&job(), &s, obs(&stats), t0);
        assert!(!v.stalled && a.is_empty());
        let (v, a) = w.evaluate(&job(), &s, obs(&stats), t0 + Duration::minutes(6));
        assert!(v.stalled);
        assert!(matches!(&a[..], [Alert::Stalled { minutes: 5, .. }]));
        let moved = Stats {
            bytes: 200,
            ..Default::default()
        };
        let (v, _) = w.evaluate(&job(), &s, obs(&moved), t0 + Duration::minutes(7));
        assert!(!v.stalled);
    }

    #[test]
    fn overdue_detection() {
        let mut w = Watchdog::default();
        let s = GlobalSettings::default();
        let now = Local::now();
        let mut state = JobState {
            baseline_established: true,
            ..Default::default()
        };
        state.last_success = Some(now - Duration::hours(3));
        let obs = Observation {
            state,
            timer: props(&[("ActiveState", "active")]),
            ..Default::default()
        };
        let (_, a) = w.evaluate(&job(), &s, obs, now);
        assert!(
            matches!(&a[..], [Alert::ProlongedFailure { message, .. }] if message.contains("No successful sync"))
        );
    }
}
