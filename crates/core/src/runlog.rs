//! Per-job log files: run markers, line parsing, classifying a run's outcome, and
//! summarizing the changes a dry run plans.
//!
//! rclone writes two line shapes depending on where output goes:
//! `2026/12/14 09:41:32 ERROR : msg` with `--log-file`, and `<3>ERROR : msg` when
//! stderr goes to the journal. Both are handled.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use chrono::Local;
use serde::{Deserialize, Serialize};

use crate::rclone::RunKind;

const MARKER_PREFIX: &str = "==== rclone-gdrive-manager:";
/// Rotate the log to `<name>.1` once it grows past this.
pub const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Severity {
    Debug,
    Info,
    Notice,
    Error,
    /// Run start/end markers written by the app.
    Marker,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Debug => "DEBUG",
            Severity::Info => "INFO",
            Severity::Notice => "NOTICE",
            Severity::Error => "ERROR",
            Severity::Marker => "RUN",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub timestamp: Option<String>,
    pub severity: Severity,
    pub text: String,
    pub raw: String,
}

/// Parse one log line. Lines without a level (stats blocks, continuation lines)
/// are treated as INFO.
pub fn parse_line(raw: &str) -> LogLine {
    let mut rest = raw.trim_end();
    let mut timestamp = None;
    if rest.starts_with(MARKER_PREFIX) {
        return LogLine {
            timestamp: None,
            severity: Severity::Marker,
            text: rest.to_string(),
            raw: raw.to_string(),
        };
    }
    // "2026/12/14 09:41:32 " (19 chars + space), optionally with microseconds.
    if rest.len() > 20
        && rest.as_bytes()[4] == b'/'
        && rest.as_bytes()[7] == b'/'
        && rest.as_bytes()[13] == b':'
    {
        if let Some(sp) = rest[11..].find(' ') {
            timestamp = Some(rest[..11 + sp].to_string());
            rest = &rest[11 + sp + 1..];
        }
    }
    // "<3>" syslog priority prefix.
    if rest.starts_with('<') && rest.len() > 3 && rest.as_bytes()[2] == b'>' {
        rest = &rest[3..];
    }
    for (tag, sev) in [
        ("DEBUG", Severity::Debug),
        ("INFO", Severity::Info),
        ("NOTICE", Severity::Notice),
        ("ERROR", Severity::Error),
        ("CRITICAL", Severity::Error),
        ("EMERGENCY", Severity::Error),
        ("ALERT", Severity::Error),
        ("WARNING", Severity::Notice),
    ] {
        if let Some(after) = rest.strip_prefix(tag) {
            let after = after.trim_start();
            if let Some(msg) = after.strip_prefix(':') {
                return LogLine {
                    timestamp,
                    severity: sev,
                    text: msg.trim().to_string(),
                    raw: raw.to_string(),
                };
            }
        }
    }
    let severity = if rest.starts_with("Failed to ") {
        Severity::Error
    } else {
        Severity::Info
    };
    LogLine {
        timestamp,
        severity,
        text: rest.trim().to_string(),
        raw: raw.to_string(),
    }
}

pub fn start_marker(kind: RunKind) -> String {
    format!(
        "{MARKER_PREFIX} run START kind={} at={} ====",
        kind.as_str(),
        Local::now().to_rfc3339()
    )
}

pub fn end_marker(kind: RunKind, result: &str) -> String {
    format!(
        "{MARKER_PREFIX} run END kind={} result={result} at={} ====",
        kind.as_str(),
        Local::now().to_rfc3339()
    )
}

/// Append lines to a job log, creating it with mode 0600.
pub fn append(path: &Path, lines: &[String]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    for l in lines {
        writeln!(f, "{l}")?;
    }
    Ok(())
}

/// Move the log aside when it is too large (keeps one previous generation).
pub fn rotate_if_large(path: &Path) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(m) if m.len() > MAX_LOG_BYTES => {
            let old = path.with_extension("log.1");
            fs::rename(path, old)
        }
        _ => Ok(()),
    }
}

/// Read up to `max_bytes` from the end of a file (whole lines only).
pub fn read_tail(path: &Path, max_bytes: u64) -> io::Result<String> {
    let mut f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let len = f.metadata()?.len();
    let start = len.saturating_sub(max_bytes);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if start > 0 {
        if let Some(nl) = text.find('\n') {
            text.drain(..=nl);
        }
    }
    Ok(text)
}

/// The lines of the most recent run: everything after the last START marker.
pub fn last_run_lines(log_text: &str) -> Vec<&str> {
    let lines: Vec<&str> = log_text.lines().collect();
    let start = lines
        .iter()
        .rposition(|l| l.starts_with(MARKER_PREFIX) && l.contains("run START"))
        .map(|i| i + 1)
        .unwrap_or(0);
    lines[start..]
        .iter()
        .copied()
        .filter(|l| !l.starts_with(MARKER_PREFIX))
        .collect()
}

/// Problems a run can end with. Each maps to a status and a recovery path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Issue {
    /// `--max-delete` tripped. rclone does NOT treat this as critical and would keep
    /// failing, so the app blocks automatic runs until the user reviews and forces.
    TooManyDeletes(String),
    /// The RCLONE_TEST check files did not match on both sides.
    AccessCheckFailed(String),
    /// The filters file changed since the last resync.
    FiltersChanged(String),
    /// No prior listings: the job has never been baselined (or they were lost).
    NeedsResync(String),
    /// Any other "Bisync critical error ... Must run --resync to recover".
    Critical(String),
    /// The local folder is on an rclone/FUSE mount, so the hook refused to run.
    UnsafeLocalPath(String),
    /// Network or remote unreachable; transient, runs keep being retried.
    Offline(String),
    /// OAuth token expired or revoked; needs re-authorization.
    AuthExpired(String),
    /// The job's RC port was taken, so rclone refused to start.
    RcPortConflict(String),
    /// Google's daily upload limit (about 750 GB a day) was reached.
    UploadLimit(String),
    /// Something else failed.
    Other(String),
}

impl Issue {
    pub fn message(&self) -> &str {
        match self {
            Issue::TooManyDeletes(m)
            | Issue::AccessCheckFailed(m)
            | Issue::FiltersChanged(m)
            | Issue::NeedsResync(m)
            | Issue::Critical(m)
            | Issue::UnsafeLocalPath(m)
            | Issue::Offline(m)
            | Issue::AuthExpired(m)
            | Issue::RcPortConflict(m)
            | Issue::UploadLimit(m)
            | Issue::Other(m) => m,
        }
    }

    pub fn title(&self) -> &'static str {
        match self {
            Issue::TooManyDeletes(_) => "Too many deletes",
            Issue::AccessCheckFailed(_) => "Access check failed",
            Issue::FiltersChanged(_) => "Filters changed",
            Issue::NeedsResync(_) => "Needs a full re-sync",
            Issue::Critical(_) => "rclone hit a serious error",
            Issue::UnsafeLocalPath(_) => "Local folder is not on a local disk",
            Issue::Offline(_) => "Offline",
            Issue::AuthExpired(_) => "Authorization expired",
            Issue::RcPortConflict(_) => "Monitoring port in use",
            Issue::UploadLimit(_) => "Google\u{2019}s daily upload limit reached",
            Issue::Other(_) => "Sync failed",
        }
    }

    /// Whether automatic runs must stop until the user reviews the job.
    pub fn blocks_automatic_runs(&self) -> bool {
        matches!(
            self,
            Issue::TooManyDeletes(_)
                | Issue::AccessCheckFailed(_)
                | Issue::FiltersChanged(_)
                | Issue::NeedsResync(_)
                | Issue::Critical(_)
                | Issue::UnsafeLocalPath(_)
                | Issue::UploadLimit(_)
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAnalysis {
    pub success: bool,
    pub issue: Option<Issue>,
    pub error_lines: Vec<String>,
    /// Files copied in either direction (from "Queue copy" lines, or RC totals).
    pub copies: u32,
    pub deletes: u32,
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Start of the error line the hooks log when they refuse to run (see
/// `hooks::check_local_folder`).
pub const REFUSAL_PREFIX: &str = "Refusing to sync:";

/// Lowercase; compared against lowercased error text.
const OFFLINE_SIGNS: &[&str] = &[
    "no such host",
    "dial tcp",
    "network is unreachable",
    "i/o timeout",
    "connection refused",
    "connection reset",
    "tls handshake timeout",
    "temporary failure in name resolution",
    "context deadline exceeded",
    "couldn't connect",
];
/// Google's daily upload quota. With --drive-stop-on-upload-limit rclone logs
/// "Received upload limit error: googleapi: Error 403: User rate limit exceeded.,
/// userRateLimitExceeded" and stops; without it the same 403 ends up in the final
/// errors after rclone gives up retrying. Lowercase.
const UPLOAD_LIMIT_SIGNS: &[&str] = &[
    "received upload limit error",
    "userratelimitexceeded",
    "user rate limit exceeded",
];
const AUTH_SIGNS: &[&str] = &[
    "invalid_grant",
    "oauth2: cannot fetch token",
    "couldn't fetch token",
    "token expired",
    "Token has been expired or revoked",
    "unauthorized_client",
    "401 Unauthorized",
    "empty token found",
];

/// Classify a finished run from its log lines and exit code.
pub fn analyze_run(lines: &[&str], exit_code: Option<i32>) -> RunAnalysis {
    let parsed: Vec<LogLine> = lines.iter().map(|l| parse_line(l)).collect();
    let mut a = RunAnalysis::default();
    let mut saw_success = false;
    for l in &parsed {
        let t = &l.text;
        if t.contains("Bisync successful") {
            saw_success = true;
        }
        if t.contains("Queue copy") {
            a.copies += 1;
        }
        if t.contains("Queue delete") {
            a.deletes += 1;
        }
        if l.severity == Severity::Error {
            a.error_lines.push(t.clone());
        }
    }
    let errors = a.error_lines.join("\n");
    let first_error = a
        .error_lines
        .iter()
        .find(|e| !e.trim_start().starts_with('-'))
        .cloned();
    let lower = errors.to_lowercase();

    let refusal = a.error_lines.iter().find(|e| e.starts_with(REFUSAL_PREFIX));
    let issue = if let Some(r) = refusal {
        Some(Issue::UnsafeLocalPath(
            r.trim_start_matches(REFUSAL_PREFIX).trim().to_string(),
        ))
    } else if errors.contains("too many deletes")
        || lines
            .iter()
            .any(|l| l.contains("Failed to bisync: too many deletes"))
    {
        let msg = a
            .error_lines
            .iter()
            .find(|e| e.contains("too many deletes"))
            .cloned()
            .unwrap_or_else(|| "Safety abort: too many deletes".into());
        Some(Issue::TooManyDeletes(msg))
    } else if errors.contains("Access test failed") || errors.contains("check file check failed") {
        Some(Issue::AccessCheckFailed(
            first_error.clone().unwrap_or_default(),
        ))
    } else if errors.contains("filters file has changed")
        || errors.contains("filters file md5 hash not found")
    {
        Some(Issue::FiltersChanged(
            a.error_lines
                .iter()
                .find(|e| e.contains("filters file"))
                .cloned()
                .unwrap_or_default(),
        ))
    } else if errors.contains("cannot find prior Path1 or Path2 listings") {
        Some(Issue::NeedsResync(first_error.clone().unwrap_or_default()))
    } else if contains_any(&lower, UPLOAD_LIMIT_SIGNS) {
        // Checked before the critical error it causes: the limit is the reason.
        Some(Issue::UploadLimit(
            a.error_lines
                .iter()
                .find(|e| contains_any(&e.to_lowercase(), UPLOAD_LIMIT_SIGNS))
                .cloned()
                .unwrap_or(errors.clone()),
        ))
    } else if contains_any(&errors, AUTH_SIGNS) {
        Some(Issue::AuthExpired(
            a.error_lines
                .iter()
                .find(|e| contains_any(e, AUTH_SIGNS))
                .cloned()
                .unwrap_or(errors.clone()),
        ))
    } else if errors.contains("Failed to start remote control")
        || errors.contains("address already in use")
    {
        Some(Issue::RcPortConflict(
            first_error.clone().unwrap_or_default(),
        ))
    } else if contains_any(&lower, OFFLINE_SIGNS) {
        Some(Issue::Offline(
            a.error_lines
                .iter()
                .find(|e| contains_any(&e.to_lowercase(), OFFLINE_SIGNS))
                .cloned()
                .unwrap_or(errors.clone()),
        ))
    } else if errors.contains("Bisync critical error") || errors.contains("Must run --resync") {
        Some(Issue::Critical(
            a.error_lines
                .iter()
                .find(|e| e.contains("critical"))
                .cloned()
                .unwrap_or(errors.clone()),
        ))
    } else {
        None
    };

    a.success = saw_success && issue.is_none() && matches!(exit_code, Some(0) | None);
    a.issue = match (&issue, a.success, exit_code) {
        (Some(_), _, _) => issue,
        (None, true, _) => None,
        (None, false, code) => Some(Issue::Other(first_error.unwrap_or_else(|| match code {
            Some(c) => format!("rclone exited with code {c}"),
            None => "rclone was terminated before finishing".into(),
        }))),
    };
    a
}

/// Paths a `copy --dry-run` would transfer ("<path>: Skipped copy as --dry-run is set").
pub fn dry_run_copies(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|raw| {
            let l = parse_line(raw);
            l.text
                .find(": Skipped copy as --dry-run is set")
                .map(|i| l.text[..i].to_string())
        })
        .collect()
}

/// Combine the newer-on-remote step with a resync plan. Those files are listed once,
/// as downloads; a resync dry run would also list some of them as uploads, only
/// because in a dry run the download never actually happened.
pub fn merge_resync_plan(
    newer_on_remote: &[String],
    resync: Vec<PlannedChange>,
) -> Vec<PlannedChange> {
    let mut out: Vec<PlannedChange> = newer_on_remote
        .iter()
        .map(|p| PlannedChange {
            action: PlannedAction::CopyToLocal,
            path: p.clone(),
        })
        .collect();
    out.extend(
        resync
            .into_iter()
            .filter(|c| !newer_on_remote.contains(&c.path)),
    );
    out
}

/// One planned change from a dry run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedChange {
    pub action: PlannedAction,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlannedAction {
    /// Copy local -> remote.
    CopyToRemote,
    /// Copy remote -> local.
    CopyToLocal,
    DeleteRemote,
    DeleteLocal,
}

impl PlannedAction {
    pub const ALL: [PlannedAction; 4] = [
        PlannedAction::CopyToRemote,
        PlannedAction::CopyToLocal,
        PlannedAction::DeleteRemote,
        PlannedAction::DeleteLocal,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PlannedAction::CopyToRemote => "upload to Drive",
            PlannedAction::CopyToLocal => "download from Drive",
            PlannedAction::DeleteRemote => "DELETE on Drive",
            PlannedAction::DeleteLocal => "DELETE locally",
        }
    }
    /// Phrase for a count, e.g. "3 uploads".
    pub fn count_phrase(self, n: usize) -> String {
        let (one, many) = match self {
            PlannedAction::CopyToRemote => ("upload", "uploads"),
            PlannedAction::CopyToLocal => ("download", "downloads"),
            PlannedAction::DeleteRemote => ("deletion on Drive", "deletions on Drive"),
            PlannedAction::DeleteLocal => ("local deletion", "local deletions"),
        };
        format!("{n} {}", if n == 1 { one } else { many })
    }
    pub fn is_delete(self) -> bool {
        matches!(
            self,
            PlannedAction::DeleteRemote | PlannedAction::DeleteLocal
        )
    }
}

/// Extract planned changes from a dry run's output. Path1 is local, Path2 the remote.
///
/// Normal runs report `- Path1    Queue copy to Path2 - <path>` and similar.
/// Resync runs (rclone 1.60) instead report:
/// 1. `- Path2    Resync will copy to Path1 - <path>` for files only on the remote,
/// 2. then, after `Resynching Path1 to Path2`, `<path>: Skipped copy as --dry-run is
///    set` for uploads. In a dry run that second phase also claims it would delete the
///    files of step 1 from the remote, because the skipped download never happened;
///    the real resync copies first, so those phantom deletions are dropped.
pub fn planned_changes(output: &str) -> Vec<PlannedChange> {
    let lines: Vec<LogLine> = output.lines().map(parse_line).collect();
    let mut out = Vec::new();
    let mut resync_downloads = std::collections::HashSet::new();
    for l in &lines {
        let Some((head, path)) = l.text.rsplit_once(" - ") else {
            continue;
        };
        let head = head.trim_start_matches('-').trim();
        let path = path.trim().to_string();
        let action = if head.contains("Queue copy to Path2") {
            PlannedAction::CopyToRemote
        } else if head.contains("Queue copy to Path1") {
            PlannedAction::CopyToLocal
        } else if head.starts_with("Path2") && head.contains("Queue delete") {
            PlannedAction::DeleteRemote
        } else if head.starts_with("Path1") && head.contains("Queue delete") {
            PlannedAction::DeleteLocal
        } else if head.contains("Resync will copy to Path1") {
            resync_downloads.insert(path.clone());
            PlannedAction::CopyToLocal
        } else {
            continue;
        };
        out.push(PlannedChange { action, path });
    }
    if resync_downloads.is_empty() && !out.is_empty() {
        // "Skipped copy" notices of a normal run repeat the queue lines.
        return out;
    }
    let mut in_resync_upload_phase = false;
    for l in &lines {
        if l.text.starts_with("Resynching Path1 to Path2") {
            in_resync_upload_phase = true;
            continue;
        }
        for (marker, is_delete) in [
            (": Skipped copy as --dry-run is set", false),
            (": Skipped delete as --dry-run is set", true),
        ] {
            let Some(idx) = l.text.find(marker) else {
                continue;
            };
            let path = l.text[..idx].to_string();
            if resync_downloads.contains(&path) {
                continue; // the download already listed, or its phantom deletion
            }
            let action = match (is_delete, in_resync_upload_phase) {
                (false, true) => PlannedAction::CopyToRemote,
                (false, false) => PlannedAction::CopyToLocal,
                (true, _) => PlannedAction::DeleteRemote,
            };
            out.push(PlannedChange { action, path });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOO_MANY: &str = r#"<5>NOTICE: bisync is EXPERIMENTAL. Don't use in production!
<3>ERROR : Safety abort: too many deletes (>50%, 7 of 9) on Path1 "/a/". Run with --force if desired.
<5>NOTICE: Bisync aborted. Please try again.
Failed to bisync: too many deletes"#;

    const FILTERS_CHANGED: &str = r#"2026/12/14 09:41:32 NOTICE: bisync is EXPERIMENTAL. Don't use in production!
2026/12/14 09:41:32 ERROR : Bisync critical error: filters file has changed (must run --resync): /x/filters.txt
2026/12/14 09:41:32 ERROR : Bisync aborted. Must run --resync to recover."#;

    const ACCESS: &str = r#"<3>ERROR : Access test failed: Path1 count 1, Path2 count 0 - RCLONE_TEST
<3>ERROR : -          Access test failed: Path1 file not found in Path2 - RCLONE_TEST
<3>ERROR : Bisync critical error: check file check failed
<3>ERROR : Bisync aborted. Must run --resync to recover."#;

    const DRY_RUN: &str = r#"<6>INFO  : - Path1    File is new                         - new.txt
<6>INFO  : Path1:    1 changes:    1 new,    0 newer,    0 older,    0 deleted
<6>INFO  : - Path2    File is newer                       - f10.txt
<6>INFO  : Applying changes
<6>INFO  : - Path1    Queue copy to Path2                 - gdrive:Docs/new.txt
<6>INFO  : - Path2    Queue copy to Path1                 - /home/u/Docs/f10.txt
<6>INFO  : - Path2    Queue delete                        - gdrive:Docs/old.txt
<6>INFO  : - Path2    Do queued copies to                 - Path1
<6>INFO  : Bisync successful"#;

    fn lines(s: &str) -> Vec<&str> {
        s.lines().collect()
    }

    #[test]
    fn parses_both_line_formats() {
        let l = parse_line("2026/12/14 09:41:32 ERROR : boom");
        assert_eq!(l.severity, Severity::Error);
        assert_eq!(l.text, "boom");
        assert_eq!(l.timestamp.as_deref(), Some("2026/12/14 09:41:32"));
        let l = parse_line("<6>INFO  : Synching Path1");
        assert_eq!(l.severity, Severity::Info);
        assert_eq!(l.text, "Synching Path1");
        let l = parse_line("2026/12/14 09:41:32.123456 NOTICE: hi");
        assert_eq!(l.severity, Severity::Notice);
        assert_eq!(parse_line("Transferred:   0 B").severity, Severity::Info);
        assert_eq!(
            parse_line(&start_marker(RunKind::Sync)).severity,
            Severity::Marker
        );
    }

    #[test]
    fn classifies_too_many_deletes_as_blocking() {
        let a = analyze_run(&lines(TOO_MANY), Some(1));
        assert!(!a.success);
        let issue = a.issue.unwrap();
        assert!(matches!(issue, Issue::TooManyDeletes(_)));
        assert!(issue.blocks_automatic_runs());
        assert!(issue.message().contains("7 of 9"));
    }

    #[test]
    fn classifies_filters_changed_and_access() {
        assert!(matches!(
            analyze_run(&lines(FILTERS_CHANGED), Some(2)).issue,
            Some(Issue::FiltersChanged(_))
        ));
        let a = analyze_run(&lines(ACCESS), Some(2));
        assert!(
            matches!(a.issue, Some(Issue::AccessCheckFailed(ref m)) if m.contains("Path2 count 0"))
        );
    }

    #[test]
    fn detects_google_daily_upload_limit() {
        // With --drive-stop-on-upload-limit (rclone 1.60 drive backend wording).
        let stopped = [
            "<3>ERROR : Google drive root 'Sync': Received upload limit error: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded",
            "<3>ERROR : big.iso: Failed to copy: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded",
            "<3>ERROR : Bisync critical error: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded",
            "<3>ERROR : Bisync aborted. Must run --resync to recover.",
        ];
        let a = analyze_run(&stopped, Some(2));
        assert!(
            matches!(a.issue, Some(Issue::UploadLimit(ref m)) if m.contains("Received upload limit error")),
            "{:?}",
            a.issue
        );
        assert!(a.issue.as_ref().unwrap().blocks_automatic_runs());
        assert_eq!(
            a.issue
                .as_ref()
                .and_then(crate::state::BlockReason::from_issue),
            Some(crate::state::BlockReason::UploadLimit)
        );
        // Without the flag: the same 403 after retries are exhausted.
        let retried = ["<3>ERROR : big.iso: Failed to copy: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded"];
        assert!(matches!(
            analyze_run(&retried, Some(1)).issue,
            Some(Issue::UploadLimit(_))
        ));
        // A plain critical error stays critical.
        let critical = [
            "<3>ERROR : Bisync critical error: path1 listing failed",
            "<3>ERROR : Bisync aborted. Must run --resync to recover.",
        ];
        assert!(matches!(
            analyze_run(&critical, Some(2)).issue,
            Some(Issue::Critical(_))
        ));
    }

    #[test]
    fn classifies_offline_and_auth_as_non_blocking() {
        let off = analyze_run(&["<3>ERROR : : error reading source root directory: Get \"https://www.googleapis.com/drive/v3/files\": dial tcp: lookup www.googleapis.com: no such host"], Some(1));
        assert!(matches!(off.issue, Some(Issue::Offline(_))));
        assert!(!off.issue.unwrap().blocks_automatic_runs());
        let auth = analyze_run(&["<3>ERROR : Failed to create file system: couldn't fetch token: invalid_grant: maybe token expired?"], Some(1));
        assert!(matches!(auth.issue, Some(Issue::AuthExpired(_))));
    }

    #[test]
    fn newer_on_remote_merges_into_resync_plan() {
        // Captured from rclone v1.60.1 `copy --update --dry-run`: both.txt is newer on
        // the remote, onlydrive.txt exists only there.
        let copy_out = "<5>NOTICE: onlydrive.txt: Skipped copy as --dry-run is set (size 5)\n<5>NOTICE: both.txt: Skipped copy as --dry-run is set (size 15)";
        let newer = dry_run_copies(copy_out);
        assert_eq!(newer, vec!["onlydrive.txt", "both.txt"]);
        let resync = vec![
            PlannedChange {
                action: PlannedAction::CopyToRemote,
                path: "both.txt".into(),
            },
            PlannedChange {
                action: PlannedAction::CopyToRemote,
                path: "onlylocal.txt".into(),
            },
        ];
        let got: Vec<_> = merge_resync_plan(&newer, resync)
            .into_iter()
            .map(|c| (c.action, c.path))
            .collect();
        assert_eq!(
            got,
            vec![
                (PlannedAction::CopyToLocal, "onlydrive.txt".to_string()),
                (PlannedAction::CopyToLocal, "both.txt".to_string()),
                (PlannedAction::CopyToRemote, "onlylocal.txt".to_string()),
            ]
        );
    }

    #[test]
    fn refusal_is_classified_and_blocks() {
        let a = analyze_run(
            &["2026/12/14 10:00:00 ERROR : Refusing to sync: /x is inside an rclone mount"],
            Some(1),
        );
        let issue = a.issue.unwrap();
        assert!(matches!(&issue, Issue::UnsafeLocalPath(m) if m.starts_with("/x is inside")));
        assert!(issue.blocks_automatic_runs());
    }

    #[test]
    fn success_and_unknown_failures() {
        let ok = analyze_run(&lines(DRY_RUN), Some(0));
        assert!(ok.success);
        assert_eq!(ok.issue, None);
        assert_eq!((ok.copies, ok.deletes), (2, 1));
        let killed = analyze_run(&["<6>INFO  : Synching"], None);
        assert!(!killed.success);
        assert!(matches!(killed.issue, Some(Issue::Other(ref m)) if m.contains("terminated")));
        let code = analyze_run(&[], Some(7));
        assert!(matches!(code.issue, Some(Issue::Other(ref m)) if m.contains("code 7")));
    }

    #[test]
    fn last_run_slicing() {
        let log = format!(
            "old line\n{}\nfirst\n{}\nsecond\nthird\n{}\n",
            start_marker(RunKind::Sync),
            start_marker(RunKind::Sync),
            end_marker(RunKind::Sync, "ok")
        );
        assert_eq!(last_run_lines(&log), vec!["second", "third"]);
        assert_eq!(last_run_lines("a\nb"), vec!["a", "b"]);
    }

    #[test]
    fn planned_changes_from_queue_lines() {
        let p = planned_changes(DRY_RUN);
        assert_eq!(p.len(), 3);
        assert_eq!(p[0].action, PlannedAction::CopyToRemote);
        assert_eq!(p[1].action, PlannedAction::CopyToLocal);
        assert_eq!(p[2].action, PlannedAction::DeleteRemote);
        assert!(p[2].action.is_delete());
    }

    /// Captured from an rclone v1.60.1 `bisync --resync --dry-run`.
    const RESYNC_DRY_RUN: &str = r#"<6>INFO  : Copying unique Path2 files to Path1
<6>INFO  : - Path2    Resync will copy to Path1           - FromDrive/shared.pdf
<6>INFO  : - Path2    Resync is doing queued copies to    - Path1
<5>NOTICE: FromDrive/shared.pdf: Skipped copy as --dry-run is set (size 2)
<6>INFO  : Resynching Path1 to Path2
<5>NOTICE: build.tmp: Skipped copy as --dry-run is set (size 2)
<5>NOTICE: Photos/beach.jpg: Skipped copy as --dry-run is set (size 2)
<5>NOTICE: FromDrive/shared.pdf: Skipped delete as --dry-run is set (size 2)
<6>INFO  : Resync updating listings
<6>INFO  : Bisync successful"#;

    #[test]
    fn resync_dry_run_directions_and_no_phantom_delete() {
        let p = planned_changes(RESYNC_DRY_RUN);
        let got: Vec<(PlannedAction, &str)> =
            p.iter().map(|c| (c.action, c.path.as_str())).collect();
        assert_eq!(
            got,
            vec![
                (PlannedAction::CopyToLocal, "FromDrive/shared.pdf"),
                (PlannedAction::CopyToRemote, "build.tmp"),
                (PlannedAction::CopyToRemote, "Photos/beach.jpg"),
            ]
        );
        assert!(!p.iter().any(|c| c.action.is_delete()));
    }

    #[test]
    fn count_phrases() {
        assert_eq!(PlannedAction::CopyToRemote.count_phrase(1), "1 upload");
        assert_eq!(
            PlannedAction::DeleteRemote.count_phrase(3),
            "3 deletions on Drive"
        );
    }

    #[test]
    fn tail_reads_whole_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("x.log");
        append(&f, &["aaaa".into(), "bbbb".into(), "cccc".into()]).unwrap();
        assert_eq!(read_tail(&f, 7).unwrap(), "cccc\n");
        assert_eq!(read_tail(&tmp.path().join("none"), 10).unwrap(), "");
    }
}
