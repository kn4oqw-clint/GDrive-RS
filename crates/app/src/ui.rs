//! Small GTK helpers shared by the main window and dialogs.

use adw::prelude::*;
use chrono::{DateTime, Local};
use relm4::{adw, gtk};

pub const CSS: &str = r#"
.status-idle { color: @success_color; }
.status-syncing { color: @accent_color; }
.status-error, .status-blocked, .status-authexpired { color: @error_color; }
.status-offline, .status-retrying { color: @warning_color; }
.status-paused { color: alpha(currentColor, 0.55); }
.alert-box { padding: 12px; border-radius: 12px; background: alpha(@warning_color, 0.15); }
.alert-box.error { background: alpha(@error_color, 0.15); }
.fact-value { font-weight: bold; }
.mono { font-family: monospace; }
.delete-line { color: @error_color; font-weight: bold; }
.job-list row { padding: 4px 2px; }
"#;

pub fn css_class_for(status: gdrive_sync_core::status::JobStatus) -> &'static str {
    use gdrive_sync_core::status::JobStatus::*;
    match status {
        Idle => "status-idle",
        Syncing => "status-syncing",
        Paused => "status-paused",
        Offline => "status-offline",
        Retrying => "status-retrying",
        Error => "status-error",
        AuthExpired => "status-authexpired",
        Blocked => "status-blocked",
    }
}

pub const STATUS_CLASSES: [&str; 8] = [
    "status-idle",
    "status-syncing",
    "status-paused",
    "status-offline",
    "status-retrying",
    "status-error",
    "status-authexpired",
    "status-blocked",
];

pub fn set_status_class(w: &impl IsA<gtk::Widget>, class: &str) {
    for c in STATUS_CLASSES {
        w.remove_css_class(c);
    }
    w.add_css_class(class);
}

/// Remove every row of a ListBox, keeping its placeholder (GTK 4.8 has no `remove_all`).
pub fn clear_list(list: &gtk::ListBox) {
    let mut child = list.first_child();
    while let Some(c) = child {
        child = c.next_sibling();
        if c.is::<gtk::ListBoxRow>() {
            list.remove(&c);
        }
    }
}

pub fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build()
}

pub fn dim_label(text: &str) -> gtk::Label {
    let l = label(text);
    l.add_css_class("dim-label");
    l
}

pub fn heading(text: &str) -> gtk::Label {
    let l = gtk::Label::builder().label(text).xalign(0.0).build();
    l.add_css_class("heading");
    l
}

pub fn format_time(t: Option<DateTime<Local>>) -> String {
    let Some(t) = t else { return "Never".into() };
    let now = Local::now();
    let delta = now.signed_duration_since(t);
    let rel = if delta.num_seconds().abs() < 60 {
        if delta.num_seconds() >= 0 {
            "just now".to_string()
        } else {
            "in under a minute".to_string()
        }
    } else if delta.num_seconds() > 0 {
        match delta.num_minutes() {
            m if m < 60 => format!("{m} min ago"),
            m if m < 60 * 24 => format!("{} h {} min ago", m / 60, m % 60),
            m => format!("{} days ago", m / (60 * 24)),
        }
    } else {
        match -delta.num_minutes() {
            m if m < 60 => format!("in {m} min"),
            m => format!("in {} h {} min", m / 60, m % 60),
        }
    };
    format!("{} ({rel})", t.format("%a %H:%M"))
}

/// Open a URI (file:// or https://) with the user's default handler.
pub fn open_uri(uri: &str) -> Result<(), String> {
    gtk::gio::AppInfo::launch_default_for_uri(uri, None::<&gtk::gio::AppLaunchContext>)
        .map_err(|e| e.to_string())
}

pub fn file_uri(path: &std::path::Path) -> String {
    gtk::gio::File::for_path(path).uri().to_string()
}

/// Ask a yes/no question; `on_yes` runs if the user picks the destructive/confirm action.
pub fn confirm(
    parent: &impl IsA<gtk::Window>,
    heading: &str,
    body: &str,
    yes_label: &str,
    destructive: bool,
    on_yes: impl Fn() + 'static,
) {
    let d = adw::MessageDialog::new(Some(parent), Some(heading), Some(body));
    d.add_response("cancel", "Cancel");
    d.add_response("yes", yes_label);
    d.set_response_appearance(
        "yes",
        if destructive {
            adw::ResponseAppearance::Destructive
        } else {
            adw::ResponseAppearance::Suggested
        },
    );
    d.set_default_response(Some("cancel"));
    d.set_close_response("cancel");
    d.connect_response(None, move |_, r| {
        if r == "yes" {
            on_yes();
        }
    });
    d.present();
}

pub fn error_dialog(parent: &impl IsA<gtk::Window>, heading: &str, body: &str) {
    let d = adw::MessageDialog::new(Some(parent), Some(heading), Some(body));
    d.add_response("ok", "OK");
    d.present();
}

/// A modal adw::Window with a header bar; returns (window, header, content box).
pub fn dialog_window(
    parent: &impl IsA<gtk::Window>,
    title: &str,
    width: i32,
    height: i32,
) -> (adw::Window, adw::HeaderBar, gtk::Box) {
    let win = adw::Window::builder()
        .transient_for(parent)
        .modal(true)
        .default_width(width)
        .default_height(height)
        .build();
    let (header, content) = set_page(&win, title);
    (win, header, content)
}

/// Replace a window's whole content with a fresh header bar and body, so one
/// window can step through several pages (edit, set up, review) instead of
/// opening a new window for each.
pub fn set_page(win: &adw::Window, title: &str) -> (adw::HeaderBar, gtk::Box) {
    let header = adw::HeaderBar::builder()
        .title_widget(&adw::WindowTitle::new(title, ""))
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    outer.append(&header);
    outer.append(&content);
    win.set_title(Some(title));
    win.set_content(Some(&outer));
    (header, content)
}

/// Show a spinner page while work runs in the background; returns the message label
/// so callers can report the current step.
pub fn loading_page(win: &adw::Window, title: &str, message: &str) -> gtk::Label {
    let (header, content) = set_page(win, title);
    header.set_show_end_title_buttons(false);
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .width_request(48)
        .height_request(48)
        .halign(gtk::Align::Center)
        .build();
    let text = label(message);
    text.set_halign(gtk::Align::Center);
    text.set_justify(gtk::Justification::Center);
    let page = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .valign(gtk::Align::Center)
        .vexpand(true)
        .margin_start(36)
        .margin_end(36)
        .build();
    page.append(&spinner);
    page.append(&text);
    content.append(&page);
    text
}

/// Run blocking work on a worker thread and deliver the result on the GTK thread.
pub fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(T) + 'static,
) {
    gtk::glib::spawn_future_local(async move {
        match gtk::gio::spawn_blocking(work).await {
            Ok(v) => done(v),
            Err(_) => eprintln!("background task panicked"),
        }
    });
}

/// A monospace, non-editable text view inside a scrolled window.
pub fn text_view(min_height: i32) -> (gtk::ScrolledWindow, gtk::TextView) {
    let tv = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(6)
        .bottom_margin(6)
        .left_margin(8)
        .right_margin(8)
        .build();
    let sw = gtk::ScrolledWindow::builder()
        .child(&tv)
        .min_content_height(min_height)
        .vexpand(true)
        .build();
    (sw, tv)
}

pub fn ensure_tags(buffer: &gtk::TextBuffer) {
    let table = buffer.tag_table();
    let add = |name: &str, props: &[(&str, &dyn ToValue)]| {
        if table.lookup(name).is_none() {
            buffer.create_tag(Some(name), props);
        }
    };
    add("error", &[("foreground", &"#e01b24"), ("weight", &700i32)]);
    add("notice", &[("foreground", &"#c88800")]);
    add("marker", &[("foreground", &"#3584e4"), ("weight", &700i32)]);
    add("debug", &[("foreground", &"#77767b")]);
    add("delete", &[("foreground", &"#e01b24"), ("weight", &700i32)]);
    add(
        "match",
        &[("background", &"#f6d32d"), ("foreground", &"#000000")],
    );
}

/// Append a log line to a buffer with severity coloring.
pub fn append_log_line(buffer: &gtk::TextBuffer, line: &str) {
    use gdrive_sync_core::runlog::{parse_line, Severity};
    let parsed = parse_line(line);
    let tag = match parsed.severity {
        Severity::Error => Some("error"),
        Severity::Notice => Some("notice"),
        Severity::Marker => Some("marker"),
        Severity::Debug => Some("debug"),
        Severity::Info => {
            (line.contains("Queue delete") || line.contains("Skipped delete")).then_some("delete")
        }
    };
    let mut end = buffer.end_iter();
    match tag {
        Some(t) => buffer.insert_with_tags_by_name(&mut end, &format!("{line}\n"), &[t]),
        None => buffer.insert(&mut end, &format!("{line}\n")),
    }
}

pub fn scroll_to_end(tv: &gtk::TextView) {
    let buffer = tv.buffer();
    let mark = buffer.create_mark(None, &buffer.end_iter(), false);
    tv.scroll_to_mark(&mark, 0.0, false, 0.0, 1.0);
    buffer.delete_mark(&mark);
}

/// An ActionRow with a widget as suffix.
pub fn row_with(title: &str, subtitle: &str, suffix: &impl IsA<gtk::Widget>) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .build();
    row.add_suffix(suffix);
    row
}

pub fn spin(min: f64, max: f64, value: f64) -> gtk::SpinButton {
    let s = gtk::SpinButton::with_range(min, max, 1.0);
    s.set_value(value);
    s.set_valign(gtk::Align::Center);
    s
}

pub fn switch(active: bool) -> gtk::Switch {
    gtk::Switch::builder()
        .active(active)
        .valign(gtk::Align::Center)
        .build()
}
