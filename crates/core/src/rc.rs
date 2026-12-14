//! rclone remote-control (RC) API client for live transfer statistics.
//!
//! Each job's bisync runs with `--rc --rc-addr=127.0.0.1:<port>`. Only read-only
//! endpoints that need no authentication are used (`core/stats`,
//! `core/transferred`), so `--rc-no-auth` is never passed and the config endpoints
//! stay closed.

use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Transferring {
    pub name: String,
    pub size: i64,
    pub bytes: i64,
    pub percentage: i64,
    pub speed: f64,
    #[serde(rename = "speedAvg")]
    pub speed_avg: f64,
    pub eta: Option<f64>,
    /// Source and destination of the copy. Newer rclone versions report them; older
    /// ones leave them empty and the direction is unknown.
    #[serde(rename = "srcFs")]
    pub src_fs: String,
    #[serde(rename = "dstFs")]
    pub dst_fs: String,
}

impl Transferring {
    pub fn direction(&self) -> Direction {
        direction(&self.src_fs, &self.dst_fs)
    }
}

/// Which way a file moves, from the source and destination rclone reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
    Unknown,
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Direction::Upload => "Uploading",
            Direction::Download => "Downloading",
            Direction::Unknown => "Copying",
        }
    }
    pub fn done_label(self) -> &'static str {
        match self {
            Direction::Upload => "Uploaded",
            Direction::Download => "Downloaded",
            Direction::Unknown => "Copied",
        }
    }
    pub fn icon_name(self) -> &'static str {
        match self {
            Direction::Upload => "go-up-symbolic",
            Direction::Download => "go-down-symbolic",
            Direction::Unknown => "document-send-symbolic",
        }
    }
}

/// Upload when a local path is copied to a remote ("name:path"), download for the
/// reverse, unknown when rclone did not say.
pub fn direction(src_fs: &str, dst_fs: &str) -> Direction {
    fn remote(fs: &str) -> bool {
        !fs.starts_with('/')
            && fs
                .split_once(':')
                .is_some_and(|(name, _)| !name.contains('/'))
    }
    if src_fs.is_empty() || dst_fs.is_empty() {
        return Direction::Unknown;
    }
    match (remote(src_fs), remote(dst_fs)) {
        (false, true) => Direction::Upload,
        (true, false) => Direction::Download,
        _ => Direction::Unknown,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    pub bytes: i64,
    #[serde(rename = "totalBytes")]
    pub total_bytes: i64,
    pub checks: i64,
    #[serde(rename = "totalChecks")]
    pub total_checks: i64,
    pub transfers: i64,
    #[serde(rename = "totalTransfers")]
    pub total_transfers: i64,
    pub deletes: i64,
    pub renames: i64,
    pub errors: i64,
    #[serde(rename = "fatalError")]
    pub fatal_error: bool,
    #[serde(rename = "lastError")]
    pub last_error: Option<String>,
    #[serde(rename = "elapsedTime")]
    pub elapsed_time: f64,
    pub speed: f64,
    pub eta: Option<f64>,
    pub transferring: Vec<Transferring>,
}

impl Stats {
    /// A fingerprint of the counters; unchanged fingerprints over time mean a stall.
    pub fn progress_fingerprint(&self) -> (i64, i64, i64, i64) {
        (self.bytes, self.checks, self.transfers, self.deletes)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferredItem {
    pub name: String,
    pub size: i64,
    pub bytes: i64,
    pub error: String,
    /// true for check-only entries (no data moved).
    pub checked: bool,
    pub started_at: String,
    pub completed_at: String,
    #[serde(rename = "srcFs")]
    pub src_fs: String,
    #[serde(rename = "dstFs")]
    pub dst_fs: String,
}

impl TransferredItem {
    pub fn direction(&self) -> Direction {
        direction(&self.src_fs, &self.dst_fs)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct TransferredResponse {
    #[serde(default)]
    transferred: Vec<TransferredItem>,
}

pub fn parse_stats(json: &str) -> Result<Stats> {
    serde_json::from_str(json).context("parsing core/stats")
}

/// Completed transfers, newest first, without check-only entries.
pub fn parse_transferred(json: &str) -> Result<Vec<TransferredItem>> {
    let r: TransferredResponse = serde_json::from_str(json).context("parsing core/transferred")?;
    let mut items: Vec<_> = r.transferred.into_iter().filter(|t| !t.checked).collect();
    items.sort_by(|a, b| b.completed_at.cmp(&a.completed_at));
    Ok(items)
}

pub struct RcClient {
    base: String,
    agent: ureq::Agent,
}

impl RcClient {
    pub fn new(port: u16) -> Self {
        Self::with_base(format!("http://127.0.0.1:{port}"))
    }

    pub fn with_base(base: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_millis(800)))
            .build()
            .into();
        Self { base, agent }
    }

    fn call(&self, method: &str) -> Result<String> {
        let mut resp = self
            .agent
            .post(&format!("{}/{method}", self.base))
            .header("Content-Type", "application/json")
            .send("{}")
            .with_context(|| format!("RC {method}"))?;
        resp.body_mut()
            .read_to_string()
            .with_context(|| format!("RC {method} body"))
    }

    pub fn stats(&self) -> Result<Stats> {
        parse_stats(&self.call("core/stats")?)
    }

    pub fn transferred(&self) -> Result<Vec<TransferredItem>> {
        parse_transferred(&self.call("core/transferred")?)
    }
}

/// Human-readable byte count.
pub fn human_bytes(n: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n.max(0.0);
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{v:.0} {}", UNITS[i])
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

pub fn human_duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direction_from_fs_names() {
        assert_eq!(
            direction("/home/u/Pictures", "gdrive:Pictures"),
            Direction::Upload
        );
        assert_eq!(
            direction("gdrive:Pictures", "/home/u/Pictures"),
            Direction::Download
        );
        assert_eq!(direction("", "gdrive:x"), Direction::Unknown);
        assert_eq!(direction("/a", "/b"), Direction::Unknown);
        let t: Transferring =
            serde_json::from_str(r#"{"name":"a","srcFs":"gdrive:{abc}","dstFs":"/home/u/a b"}"#)
                .unwrap();
        assert_eq!(t.direction(), Direction::Download);
    }

    /// Captured from rclone v1.60.1 `bisync --rc` mid-transfer.
    pub const STATS_FIXTURE: &str = r#"{
	"bytes": 1306635, "checks": 1, "deletedDirs": 0, "deletes": 0, "elapsedTime": 2.505800653,
	"errors": 0, "eta": 3, "fatalError": false, "renames": 0, "retryError": false,
	"speed": 522246.0527718001, "totalBytes": 3000011, "totalChecks": 1, "totalTransfers": 3,
	"transferTime": 0,
	"transferring": [{"bytes": 1306624, "eta": 3, "group": "global_stats", "name": "big.bin",
		"percentage": 43, "size": 3000000, "speed": 523876.12644789927, "speedAvg": 522223.2981575755}],
	"transfers": 2
}"#;

    const TRANSFERRED_FIXTURE: &str = r#"{"transferred": [
		{"error": "", "name": "f10.txt", "size": 7, "bytes": 0, "checked": true,
		 "started_at": "2026-12-14T09:41:44.038159449-06:00", "completed_at": "2026-12-14T09:41:44.038176801-06:00", "group": "global_stats"},
		{"error": "", "name": "f10.txt", "size": 7, "bytes": 7, "checked": false,
		 "started_at": "2026-12-14T09:41:44.038179547-06:00", "completed_at": "2026-12-14T09:41:44.038363342-06:00", "group": "global_stats"},
		{"error": "", "name": "new.txt", "size": 4, "bytes": 4, "checked": false,
		 "started_at": "2026-12-14T09:41:44.1-06:00", "completed_at": "2026-12-14T09:41:44.2-06:00", "group": "global_stats"}]}"#;

    #[test]
    fn parses_real_stats() {
        let s = parse_stats(STATS_FIXTURE).unwrap();
        assert_eq!(s.total_transfers, 3);
        assert_eq!(s.transferring.len(), 1);
        let t = &s.transferring[0];
        assert_eq!(t.name, "big.bin");
        assert_eq!(t.percentage, 43);
        assert_eq!(t.eta, Some(3.0));
        assert!(!s.fatal_error);
    }

    #[test]
    fn parses_stats_with_null_eta_and_missing_fields() {
        let s = parse_stats(r#"{"bytes":0,"eta":null,"speed":0}"#).unwrap();
        assert_eq!(s.eta, None);
        assert!(s.transferring.is_empty());
    }

    #[test]
    fn transferred_skips_checks_and_sorts_newest_first() {
        let t = parse_transferred(TRANSFERRED_FIXTURE).unwrap();
        assert_eq!(
            t.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
            vec!["new.txt", "f10.txt"]
        );
    }

    #[test]
    fn humanizers() {
        assert_eq!(human_bytes(512.0), "512 B");
        assert_eq!(human_bytes(1536.0), "1.5 KiB");
        assert_eq!(human_bytes(3.0 * 1024.0 * 1024.0 * 1024.0), "3.0 GiB");
        assert_eq!(human_duration(5.0), "5s");
        assert_eq!(human_duration(125.0), "2m 05s");
        assert_eq!(human_duration(7300.0), "2h 01m");
    }
}
