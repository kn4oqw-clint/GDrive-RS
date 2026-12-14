//! Desktop notifications (freedesktop, via D-Bus).

use gdrive_sync_core::APP_ID;

/// Show a notification and wait for the daemon to accept it (used by short-lived hooks).
pub fn send_blocking(summary: &str, body: &str, urgent: bool) {
    let mut n = notify_rust::Notification::new();
    n.appname("rclone Google Drive Sync")
        .summary(summary)
        .body(body)
        .icon(APP_ID);
    if urgent {
        n.urgency(notify_rust::Urgency::Critical);
    }
    if let Err(e) = n.show() {
        eprintln!("notification failed: {e}");
    }
}

/// Show a notification from a background thread so the UI never waits on D-Bus.
pub fn send(summary: &str, body: &str, urgent: bool) {
    let (summary, body) = (summary.to_string(), body.to_string());
    std::thread::spawn(move || send_blocking(&summary, &body, urgent));
}
