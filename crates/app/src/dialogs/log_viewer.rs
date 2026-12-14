//! Full log viewer: the job's rclone log file or its systemd journal, filtered by
//! severity and free-text search, with errors highlighted.

use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;

use adw::prelude::*;
use gdrive_sync_core::config::Job;
use gdrive_sync_core::runlog::{self, parse_line, Severity};
use gdrive_sync_core::units::{manual_unit_name, service_name};
use gdrive_sync_core::AppPaths;
use relm4::{adw, gtk};

use crate::ui;

const MAX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LINES_SHOWN: usize = 8000;

pub fn open(parent: &gtk::Window, paths: &AppPaths, job: &Job) {
    let (win, header, content) =
        ui::dialog_window(parent, &format!("Log: {}", job.display_label()), 1000, 720);
    // A viewer, not a decision: keep the main window usable while it is open.
    win.set_modal(false);
    let sources = gtk::StringList::new(&["rclone log file", "systemd journal"]);
    let source = gtk::DropDown::builder().model(&sources).build();
    let levels = gtk::StringList::new(&[
        "All levels",
        "Notices and errors",
        "Errors only",
        "Run markers only",
    ]);
    let level = gtk::DropDown::builder().model(&levels).build();
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search")
        .hexpand(true)
        .build();
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some("Reload"));
    header.pack_start(&refresh);

    let bar = gtk::Box::builder()
        .spacing(8)
        .margin_start(12)
        .margin_end(12)
        .margin_top(8)
        .margin_bottom(8)
        .build();
    bar.append(&source);
    bar.append(&level);
    bar.append(&search);
    let info = ui::dim_label("");
    info.set_margin_start(12);
    let (scroll, view) = ui::text_view(400);
    ui::ensure_tags(&view.buffer());
    content.append(&bar);
    content.append(&info);
    content.append(&scroll);

    let raw: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let render = {
        let (raw, view, level, search, info) = (
            raw.clone(),
            view.clone(),
            level.clone(),
            search.clone(),
            info.clone(),
        );
        move || {
            let min = match level.selected() {
                1 => Severity::Notice,
                2 => Severity::Error,
                3 => Severity::Marker,
                _ => Severity::Debug,
            };
            let needle = search.text().to_lowercase();
            let lines = raw.borrow();
            let matching: Vec<&String> = lines
                .iter()
                .filter(|l| {
                    let sev = parse_line(l).severity;
                    // Markers always show so runs stay delimited.
                    (sev >= min || sev == Severity::Marker)
                        && (needle.is_empty() || l.to_lowercase().contains(&needle))
                })
                .collect();
            let shown = &matching[matching.len().saturating_sub(MAX_LINES_SHOWN)..];
            let buffer = view.buffer();
            buffer.set_text("");
            for l in shown {
                ui::append_log_line(&buffer, l);
            }
            if !needle.is_empty() {
                highlight(&buffer, &needle);
            }
            let errors = lines
                .iter()
                .filter(|l| parse_line(l).severity == Severity::Error)
                .count();
            info.set_label(&format!(
                "{} lines, {} errors, showing {}{}",
                lines.len(),
                errors,
                shown.len(),
                if matching.len() > shown.len() {
                    " (newest only)"
                } else {
                    ""
                }
            ));
            ui::scroll_to_end(&view);
        }
    };
    let render = Rc::new(render);

    let load = {
        let (raw, render, source) = (raw.clone(), render.clone(), source.clone());
        let log_file = paths.log_file(&job.id);
        let units = [service_name(&job.id), manual_unit_name(&job.id)];
        move || {
            let journal = source.selected() == 1;
            let (log_file, units) = (log_file.clone(), units.clone());
            let (raw, render) = (raw.clone(), render.clone());
            ui::run_blocking(
                move || {
                    if journal {
                        let mut cmd = Command::new("journalctl");
                        cmd.args(["--user", "--no-pager", "-o", "short-iso", "-n", "5000"]);
                        for u in &units {
                            cmd.args(["-u", u]);
                        }
                        match cmd.output() {
                            Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
                            Err(e) => format!("ERROR : could not run journalctl: {e}"),
                        }
                    } else {
                        let mut text = String::new();
                        // Include the rotated generation so recent history is not cut off.
                        let rotated = log_file.with_extension("log.1");
                        if let Ok(old) = runlog::read_tail(&rotated, MAX_BYTES / 2) {
                            text.push_str(&old);
                        }
                        match runlog::read_tail(&log_file, MAX_BYTES) {
                            Ok(t) => text.push_str(&t),
                            Err(e) => text.push_str(&format!(
                                "ERROR : could not read {}: {e}",
                                log_file.display()
                            )),
                        }
                        if text.is_empty() {
                            text = "NOTICE: No log yet. The log fills once the job has run.".into();
                        }
                        text
                    }
                },
                move |text| {
                    *raw.borrow_mut() = text.lines().map(String::from).collect();
                    render();
                },
            );
        }
    };
    let load = Rc::new(load);
    load();
    {
        let load = load.clone();
        refresh.connect_clicked(move |_| load());
    }
    {
        let load = load.clone();
        source.connect_selected_notify(move |_| load());
    }
    {
        let render = render.clone();
        level.connect_selected_notify(move |_| render());
    }
    search.connect_search_changed(move |_| render());
    win.present();
}

fn highlight(buffer: &gtk::TextBuffer, needle: &str) {
    let text = buffer
        .text(&buffer.start_iter(), &buffer.end_iter(), false)
        .to_lowercase();
    let byte_to_char: std::collections::HashMap<usize, usize> = text
        .char_indices()
        .enumerate()
        .map(|(c, (b, _))| (b, c))
        .collect();
    let needle_chars = needle.chars().count() as i32;
    for (b, _) in text.match_indices(needle) {
        if let Some(&c) = byte_to_char.get(&b) {
            let start = buffer.iter_at_offset(c as i32);
            let end = buffer.iter_at_offset(c as i32 + needle_chars);
            buffer.apply_tag_by_name("match", &start, &end);
        }
    }
}
