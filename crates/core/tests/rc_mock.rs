//! Mocks the rclone RC API with a tiny HTTP server and checks that polled stats flow
//! through the watchdog into the state the dashboard renders.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use chrono::Local;
use gdrive_sync_core::config::{GlobalSettings, Job};
use gdrive_sync_core::rc::RcClient;
use gdrive_sync_core::status::{overall, JobStatus, Observation, OverallStatus, Watchdog};
use gdrive_sync_core::units::UnitProps;

const STATS: &str = r#"{"bytes":1306635,"checks":1,"deletes":0,"elapsedTime":2.5,"errors":1,"eta":3,
"fatalError":false,"renames":0,"speed":522246.05,"totalBytes":3000011,"totalChecks":1,"totalTransfers":3,
"transferring":[{"bytes":1306624,"eta":3,"name":"big.bin","percentage":43,"size":3000000,"speed":523876.1,"speedAvg":522223.3}],
"transfers":2}"#;
const TRANSFERRED: &str = r#"{"transferred":[{"error":"","name":"new.txt","size":4,"bytes":4,"checked":false,
"started_at":"2026-12-14T09:41:44.1-06:00","completed_at":"2026-12-14T09:41:44.2-06:00"}]}"#;

/// Serve canned responses keyed by request path; returns the port and a hit counter.
fn mock_rc() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            h.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).unwrap();
            let (status, payload) = if request_line.starts_with("POST /core/stats ") {
                ("200 OK", STATS)
            } else if request_line.starts_with("POST /core/transferred ") {
                ("200 OK", TRANSFERRED)
            } else {
                ("404 Not Found", r#"{"error":"not found"}"#)
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });
    (port, hits)
}

#[test]
fn rc_stats_drive_the_dashboard_state() {
    let (port, hits) = mock_rc();
    let client = RcClient::new(port);
    let stats = client.stats().unwrap();
    let transferred = client.transferred().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    let job = Job {
        id: "docs".into(),
        ..Job::default()
    };
    let running = UnitProps(
        [("ActiveState", "activating"), ("SubState", "start")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    );
    let obs = Observation {
        service: Some(running),
        stats: Some(stats),
        transferred,
        ..Default::default()
    };
    let mut wd = Watchdog::default();
    let (view, alerts) = wd.evaluate(&job, &GlobalSettings::default(), obs, Local::now());

    assert!(alerts.is_empty());
    assert_eq!(view.status, JobStatus::Syncing);
    assert!(view.running);
    assert_eq!(view.headline, "Synchronizing");
    assert_eq!(view.detail, "2 of 3 files, 510.0 KiB/s");
    assert_eq!(view.errors, 1);
    let live = &view.stats.as_ref().unwrap().transferring;
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].name, "big.bin");
    assert_eq!(live[0].percentage, 43);
    assert_eq!(view.transferred[0].name, "new.txt");
    assert_eq!(
        overall(&[view.status, JobStatus::Idle]),
        OverallStatus::Syncing
    );
}

#[test]
fn rc_unreachable_is_an_error_not_a_panic() {
    // Bind and drop to get a port that is (almost certainly) closed.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let client = RcClient::new(port);
    assert!(client.stats().is_err());
}

#[test]
fn rc_http_errors_surface() {
    let (port, _) = mock_rc();
    let client = RcClient::with_base(format!("http://127.0.0.1:{port}/nope"));
    assert!(client.stats().is_err());
}
