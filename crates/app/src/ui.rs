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
.state-ok { color: @success_color; }
.state-active { color: @accent_color; }
.state-warning { color: @warning_color; }
.state-error { color: @error_color; }
.state-neutral { color: alpha(currentColor, 0.55); }
.sidebar-section { margin: 12px 12px 2px 18px; }
.task-strip { padding: 8px 18px; border-top: 1px solid alpha(currentColor, 0.12); }
.task-chip { padding: 4px 12px; }
.error-banner { padding: 10px 14px; border-radius: 12px; background: alpha(@error_color, 0.15); }
.overview-row { padding: 10px 12px; }
.row-progress { min-width: 120px; }
.status-card { padding: 18px; }
.banner-actions { margin-top: 6px; }
.direction-up { color: @accent_color; }
.direction-down { color: @success_color; }
.alert-box.info { background: alpha(@accent_bg_color, 0.12); }
.section-heading { font-weight: 800; font-size: 1.05em; }
.dim-label { opacity: 0.72; }
.navigation-sidebar > row:selected { background-color: alpha(@accent_bg_color, 0.16); color: @accent_color; }
.navigation-sidebar > row:selected .dim-label { color: inherit; opacity: 0.85; }
.inventory-list > row { padding-top: 3px; padding-bottom: 3px; }
.inventory-header { padding: 6px 18px 6px 62px; }
.inventory-header label { font-weight: bold; }
.inventory-column { font-feature-settings: "tnum"; }
.inventory-row { margin-right: 12px; }
.inventory-partial { font-style: italic; }
"#;

pub const STATE_CLASSES: [&str; 5] = [
    "state-ok",
    "state-active",
    "state-warning",
    "state-error",
    "state-neutral",
];

/// A job row for the sidebar and the overview: folder icon, name, muted state and a
/// trailing status symbol (or spinner while previewing). The symbol shape and the text
/// carry the state too, so color is never the only signal.
pub struct StatusRow {
    pub row: gtk::ListBoxRow,
    name: gtk::Label,
    sub: gtk::Label,
    icon: gtk::Image,
    spinner: gtk::Spinner,
    trail: Option<gtk::Label>,
    /// Overview only: per-job progress under the state text.
    pub progress: Option<gtk::ProgressBar>,
    /// Overview only: trailing slot for the inline action and the row menu.
    pub end: Option<gtk::Box>,
    /// Overview only: the stacked text column and the name line the progress bar
    /// moves between (beside the name when wide, under the state text when narrow).
    text: gtk::Box,
    name_line: gtk::Box,
    last: std::cell::RefCell<String>,
}

impl StatusRow {
    /// `overview`: wider row with the state repeated as text beside the symbol.
    pub fn new(job: &gdrive_sync_core::Job, overview: bool) -> Self {
        let folder = gtk::Image::from_icon_name("folder-symbolic");
        if overview {
            folder.set_pixel_size(24);
        }
        let name = gtk::Label::builder()
            .label(job.display_label())
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        name.add_css_class(if overview { "heading" } else { "body" });
        let sub = gtk::Label::builder()
            .label("Checking…")
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        sub.add_css_class("dim-label");
        sub.add_css_class("caption");
        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let name_line = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        name_line.append(&name);
        text.append(&name_line);
        text.append(&sub);
        let progress = overview.then(|| {
            let p = gtk::ProgressBar::builder()
                .visible(false)
                .margin_top(4)
                .build();
            p.add_css_class("row-progress");
            text.append(&p);
            p
        });
        let icon = gtk::Image::from_icon_name("content-loading-symbolic");
        let spinner = gtk::Spinner::builder().visible(false).build();
        let content = gtk::Box::builder()
            .spacing(12)
            .margin_start(if overview { 12 } else { 6 })
            .margin_end(if overview { 12 } else { 6 })
            .margin_top(if overview { 10 } else { 4 })
            .margin_bottom(if overview { 10 } else { 4 })
            .build();
        content.append(&folder);
        content.append(&text);
        let trail = overview.then(|| gtk::Label::builder().xalign(0.0).width_chars(14).build());
        content.append(&spinner);
        content.append(&icon);
        if let Some(t) = &trail {
            content.append(t);
        }
        let end = overview.then(|| {
            let b = gtk::Box::builder()
                .spacing(6)
                .valign(gtk::Align::Center)
                .build();
            content.append(&b);
            b
        });
        let row = gtk::ListBoxRow::builder().child(&content).build();
        row.set_widget_name(&job.id);
        let paths = format!("{} ⇄ {}", job.local_path.display(), job.remote_spec());
        row.set_tooltip_text(Some(&paths));
        StatusRow {
            row,
            name,
            sub,
            icon,
            spinner,
            trail,
            progress,
            end,
            text,
            name_line,
            last: Default::default(),
        }
    }

    /// Update in place (no rebuild), and only when something changed, so focus and
    /// selection survive polling.
    pub fn set_state(
        &self,
        job: &gdrive_sync_core::Job,
        state: gdrive_sync_core::preview::DisplayState,
        sub: &str,
    ) {
        let key = format!("{state:?}|{sub}|{}", job.display_label());
        if *self.last.borrow() == key {
            return;
        }
        *self.last.borrow_mut() = key;
        self.name.set_label(job.display_label());
        self.sub.set_label(sub);
        let previewing = state == gdrive_sync_core::preview::DisplayState::Previewing;
        self.spinner.set_visible(previewing);
        self.spinner.set_spinning(previewing);
        self.icon.set_visible(!previewing);
        self.icon.set_icon_name(Some(state.icon_name()));
        for c in STATE_CLASSES {
            self.icon.remove_css_class(c);
        }
        self.icon.add_css_class(state.css_class());
        if let Some(t) = &self.trail {
            t.set_label(state.label());
        }
        let desc = format!(
            "{}: {}. {} ⇄ {}",
            job.display_label(),
            sub,
            job.local_path.display(),
            job.remote_spec()
        );
        self.row
            .update_property(&[gtk::accessible::Property::Description(&desc)]);
    }
}

impl StatusRow {
    /// Overview only: put the progress bar beside the name (wide) or under the state
    /// text (narrow). Moves the existing bar, so its value is kept.
    pub fn set_wide(&self, wide: bool) {
        let Some(p) = &self.progress else {
            return;
        };
        let target = if wide { &self.name_line } else { &self.text };
        if p.parent().as_ref() == Some(target.upcast_ref()) {
            return;
        }
        p.unparent();
        p.set_hexpand(wide);
        p.set_valign(gtk::Align::Center);
        p.set_margin_top(if wide { 0 } else { 4 });
        target.append(p);
    }

    /// Overview only: the state text at the end of the row.
    pub fn set_trail(&self, text: &str) {
        if let Some(t) = &self.trail {
            if t.label().as_str() != text {
                t.set_label(text);
            }
        }
    }
}

pub fn set_state_class(w: &impl IsA<gtk::Widget>, class: &str) {
    for c in STATE_CLASSES {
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

/// "Last synced 5 min ago" or "Never synced", for the overview rows.
pub fn last_synced(t: Option<DateTime<Local>>) -> String {
    match t {
        Some(t) => format!("Last synced {}", relative(t)),
        None => "Never synced".into(),
    }
}

pub fn format_time(t: Option<DateTime<Local>>) -> String {
    let Some(t) = t else { return "Never".into() };
    format!("{} ({})", t.format("%a %H:%M"), relative(t))
}

/// "just now", "5 min ago", "in 2 h 5 min".
pub fn relative(t: DateTime<Local>) -> String {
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
    rel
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
