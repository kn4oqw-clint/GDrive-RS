//! Exclusion manager: browse the local folder (or the Drive folder), exclude or
//! include individual files and folders, manage pattern rules, edit everything as
//! text, and preview the generated rclone filter file.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gdrive_sync_core::config::{AppConfig, Job};
use gdrive_sync_core::filters::{
    parse_rules_text, render_filter_file, rules_to_text, Action, FilterMatcher, FilterMode,
    FilterRule, RuleTarget,
};
use gdrive_sync_core::rc::human_bytes;
use gdrive_sync_core::remote::{self, Entry};
use relm4::{adw, gtk};

use crate::app::{AppMsg, WindowHandoff};
use crate::ui;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Local,
    Remote,
}

struct State {
    job: Job,
    cfg: AppConfig,
    mode: FilterMode,
    rules: Vec<FilterRule>,
    cwd: String,
    source: Source,
    entries: Vec<Entry>,
    listing_error: Option<String>,
}

impl State {
    fn matcher(&self) -> FilterMatcher {
        FilterMatcher::new(self.mode, &self.rules, &self.job.check_filename)
    }

    fn rel(&self, name: &str) -> String {
        if self.cwd.is_empty() {
            name.to_string()
        } else {
            format!("{}/{name}", self.cwd)
        }
    }

    /// The explicit path rule for this path, if one exists.
    fn rule_for(&self, rel: &str, is_dir: bool) -> Option<usize> {
        self.rules.iter().position(|r| match &r.target {
            RuleTarget::Folder(p) => is_dir && p == rel,
            RuleTarget::File(p) => !is_dir && p == rel,
            RuleTarget::Pattern(_) => false,
        })
    }
}

struct Widgets {
    win: adw::Window,
    path_label: gtk::Label,
    up: gtk::Button,
    entries: gtk::ListBox,
    spinner: gtk::Spinner,
    rules: gtk::ListBox,
    preview: gtk::TextView,
    text_editor: gtk::TextView,
    text_error: gtk::Label,
    mode_hint: gtk::Label,
}

type Shared = Rc<RefCell<State>>;

pub fn open(
    parent: &gtk::Window,
    cfg: &AppConfig,
    job: Job,
    tx: relm4::Sender<AppMsg>,
    handoff: WindowHandoff,
) {
    let state: Shared = Rc::new(RefCell::new(State {
        mode: job.filter_mode,
        rules: job.rules.clone(),
        cwd: String::new(),
        source: Source::Local,
        entries: Vec::new(),
        listing_error: None,
        cfg: cfg.clone(),
        job: job.clone(),
    }));

    let (win, header, content) = ui::dialog_window(
        parent,
        &format!("Exclusions: {}", job.display_label()),
        1100,
        800,
    );
    let cancel = gtk::Button::with_label("Cancel");
    let save = gtk::Button::with_label("Save Rules");
    save.add_css_class("suggested-action");
    header.pack_start(&cancel);
    header.pack_end(&save);
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);

    // Mode selector.
    let modes = gtk::StringList::new(&[
        "Sync everything except what I exclude",
        "Sync only what I include",
    ]);
    let mode_drop = gtk::DropDown::builder().model(&modes).build();
    mode_drop.set_selected(if job.filter_mode == FilterMode::Include {
        1
    } else {
        0
    });
    let mode_hint = ui::dim_label("");
    let mode_box = gtk::Box::builder()
        .spacing(12)
        .margin_start(12)
        .margin_end(12)
        .margin_top(12)
        .build();
    mode_box.append(&gtk::Label::new(Some("Mode:")));
    mode_box.append(&mode_drop);
    mode_box.append(&mode_hint);

    // Browser (left).
    let sources = gtk::StringList::new(&["Local folder", "Google Drive folder"]);
    let source_drop = gtk::DropDown::builder().model(&sources).build();
    let up = gtk::Button::from_icon_name("go-up-symbolic");
    up.set_tooltip_text(Some("Parent folder"));
    let path_label = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::Start)
        .build();
    path_label.add_css_class("mono");
    let spinner = gtk::Spinner::new();
    let nav = gtk::Box::builder().spacing(6).build();
    nav.append(&source_drop);
    nav.append(&up);
    nav.append(&path_label);
    nav.append(&spinner);
    let entries = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    entries.add_css_class("boxed-list");
    let entries_scroll = gtk::ScrolledWindow::builder()
        .child(&entries)
        .vexpand(true)
        .min_content_width(460)
        .build();
    let browser = gtk::Box::new(gtk::Orientation::Vertical, 8);
    browser.append(&ui::heading("Browse"));
    browser.append(&ui::dim_label("Open a folder by clicking its name. Use the button on a row to exclude or include exactly that file or folder."));
    browser.append(&nav);
    browser.append(&entries_scroll);
    browser.set_hexpand(true);

    // Rules (right).
    let rules = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    rules.add_css_class("boxed-list");
    let placeholder = ui::dim_label("No rules: everything is synced.");
    placeholder.set_margin_top(12);
    placeholder.set_margin_bottom(12);
    placeholder.set_halign(gtk::Align::Center);
    rules.set_placeholder(Some(&placeholder));
    let rules_scroll = gtk::ScrolledWindow::builder()
        .child(&rules)
        .vexpand(true)
        .min_content_height(200)
        .build();

    let actions = gtk::StringList::new(&["Exclude (-)", "Include (+)"]);
    let action_drop = gtk::DropDown::builder().model(&actions).build();
    let pattern_entry = gtk::Entry::builder()
        .placeholder_text("Pattern, e.g. *.tmp or **/node_modules/**")
        .hexpand(true)
        .build();
    let add_pattern = gtk::Button::with_label("Add");
    let pattern_box = gtk::Box::builder().spacing(6).build();
    pattern_box.append(&action_drop);
    pattern_box.append(&pattern_entry);
    pattern_box.append(&add_pattern);
    let pattern_help = ui::dim_label(
        "Patterns follow rclone filter syntax: a leading / anchors at the sync root, * stays within one folder, ** crosses folders, {a,b} lists alternatives. First matching rule wins.",
    );
    pattern_help.add_css_class("caption");

    let (editor_scroll, text_editor) = ui::text_view(140);
    text_editor.set_editable(true);
    let text_error = ui::label("");
    text_error.add_css_class("status-error");
    text_error.set_visible(false);
    let apply_text = gtk::Button::builder()
        .label("Apply Text")
        .halign(gtk::Align::Start)
        .build();
    let editor_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    editor_box.append(&ui::dim_label("One rule per line: \"- pattern\" excludes, \"+ pattern\" includes. Lines starting with # are ignored."));
    editor_box.append(&editor_scroll);
    editor_box.append(&text_error);
    editor_box.append(&apply_text);
    let editor_exp = gtk::Expander::builder()
        .label("Advanced: edit rules as text")
        .child(&editor_box)
        .build();

    let (preview_scroll, preview) = ui::text_view(140);
    let preview_exp = gtk::Expander::builder()
        .label("Preview generated filter file")
        .child(&preview_scroll)
        .build();

    let side = gtk::Box::new(gtk::Orientation::Vertical, 8);
    side.append(&ui::heading("Rules"));
    side.append(&rules_scroll);
    side.append(&pattern_box);
    side.append(&pattern_help);
    side.append(&editor_exp);
    side.append(&preview_exp);
    side.set_hexpand(true);

    let panes = gtk::Box::builder()
        .spacing(18)
        .margin_start(12)
        .margin_end(12)
        .margin_top(12)
        .margin_bottom(12)
        .homogeneous(true)
        .vexpand(true)
        .build();
    panes.append(&browser);
    panes.append(&side);

    let note = ui::dim_label(
        "Saving changed rules requires a new baseline: rclone bisync refuses to run after a filter change until a reviewed re-sync. Files already synced are not deleted when you exclude them; they simply stop syncing.",
    );
    note.set_margin_start(12);
    note.set_margin_end(12);
    note.set_margin_bottom(12);

    content.append(&mode_box);
    content.append(&panes);
    content.append(&note);

    let w = Rc::new(Widgets {
        win: win.clone(),
        path_label,
        up: up.clone(),
        entries,
        spinner,
        rules,
        preview,
        text_editor,
        text_error,
        mode_hint,
    });

    refresh_rules(&state, &w);
    load_listing(&state, &w);

    {
        let (state, w) = (state.clone(), w.clone());
        mode_drop.connect_selected_notify(move |d| {
            state.borrow_mut().mode = if d.selected() == 1 {
                FilterMode::Include
            } else {
                FilterMode::Exclude
            };
            refresh_rules(&state, &w);
            render_entries(&state, &w);
        });
    }
    {
        let (state, w) = (state.clone(), w.clone());
        source_drop.connect_selected_notify(move |d| {
            {
                let mut s = state.borrow_mut();
                s.source = if d.selected() == 1 {
                    Source::Remote
                } else {
                    Source::Local
                };
                s.cwd.clear();
            }
            load_listing(&state, &w);
        });
    }
    {
        let (state, w2) = (state.clone(), w.clone());
        up.connect_clicked(move |_| {
            {
                let mut s = state.borrow_mut();
                s.cwd = s
                    .cwd
                    .rsplit_once('/')
                    .map(|(p, _)| p.to_string())
                    .unwrap_or_default();
            }
            load_listing(&state, &w2);
        });
    }
    {
        let (state, w) = (state.clone(), w.clone());
        let entry = pattern_entry.clone();
        let add = move || {
            let action = if action_drop.selected() == 1 {
                '+'
            } else {
                '-'
            };
            let text = entry.text().trim().to_string();
            if text.is_empty() {
                return;
            }
            match parse_rules_text(&format!("{action} {text}")) {
                Ok(mut parsed) => {
                    state.borrow_mut().rules.append(&mut parsed);
                    entry.set_text("");
                    w.text_error.set_visible(false);
                    refresh_rules(&state, &w);
                    render_entries(&state, &w);
                }
                Err(e) => {
                    w.text_error
                        .set_label(&format!("Pattern not added: {}", e.message));
                    w.text_error.set_visible(true);
                }
            }
        };
        let add = Rc::new(add);
        let a = add.clone();
        add_pattern.connect_clicked(move |_| a());
        pattern_entry.connect_activate(move |_| add());
    }
    {
        let (state, w) = (state.clone(), w.clone());
        apply_text.connect_clicked(move |_| {
            let buf = w.text_editor.buffer();
            let text = buf.text(&buf.start_iter(), &buf.end_iter(), false);
            match parse_rules_text(&text) {
                Ok(parsed) => {
                    state.borrow_mut().rules = parsed;
                    w.text_error.set_visible(false);
                    refresh_rules(&state, &w);
                    render_entries(&state, &w);
                }
                Err(e) => {
                    w.text_error.set_label(&format!("Not applied: {e}"));
                    w.text_error.set_visible(true);
                }
            }
        });
    }
    {
        let win = win.clone();
        cancel.connect_clicked(move |_| win.close());
    }
    {
        let (state, win) = (state.clone(), win.clone());
        save.connect_clicked(move |_| {
            let s = state.borrow();
            // The app continues in this window (re-baseline review) or closes it.
            ui::loading_page(&win, "Saving Exclusions", "Writing the new filter rules...");
            handoff.borrow_mut().insert(s.job.id.clone(), win.clone());
            tx.emit(AppMsg::FiltersSaved(
                s.job.id.clone(),
                s.mode,
                s.rules.clone(),
            ));
        });
    }
    win.present();
}

fn load_listing(state: &Shared, w: &Rc<Widgets>) {
    let (cfg, job, cwd, source) = {
        let s = state.borrow();
        (s.cfg.clone(), s.job.clone(), s.cwd.clone(), s.source)
    };
    w.spinner.start();
    w.up.set_sensitive(!cwd.is_empty());
    let root = match source {
        Source::Local => job.local_path.display().to_string(),
        Source::Remote => job.remote_spec(),
    };
    w.path_label.set_label(&if cwd.is_empty() {
        format!("{root}/")
    } else {
        format!("{root}/{cwd}/")
    });
    let (state, w) = (state.clone(), w.clone());
    ui::run_blocking(
        move || match source {
            Source::Local => remote::list_local_dir(&job.local_path, &cwd),
            Source::Remote => remote::list_remote_dir(&cfg, &job, &cwd),
        },
        move |r| {
            w.spinner.stop();
            {
                let mut s = state.borrow_mut();
                match r {
                    Ok(entries) => {
                        s.entries = entries;
                        s.listing_error = None;
                    }
                    Err(e) => {
                        s.entries.clear();
                        s.listing_error = Some(format!("{e:#}"));
                    }
                }
            }
            render_entries(&state, &w);
        },
    );
}

fn render_entries(state: &Shared, w: &Rc<Widgets>) {
    ui::clear_list(&w.entries);
    let s = state.borrow();
    if let Some(e) = &s.listing_error {
        let l = ui::label(&format!("Could not list this folder: {e}"));
        l.add_css_class("status-error");
        l.set_margin_top(12);
        l.set_margin_bottom(12);
        l.set_margin_start(12);
        w.entries.append(&l);
        return;
    }
    let matcher = s.matcher();
    for entry in &s.entries {
        let rel = s.rel(&entry.name);
        let row = adw::ActionRow::builder()
            .title(gtk::glib::markup_escape_text(&entry.name).as_str())
            .build();
        if !entry.is_dir && rel == s.job.check_filename {
            row.add_prefix(&gtk::Image::from_icon_name("emblem-system-symbolic"));
            row.set_subtitle("Access check file: always synced, cannot be excluded");
            w.entries.append(&row);
            continue;
        }
        let excluded = matcher.is_excluded(&rel, entry.is_dir);
        let explicit = s.rule_for(&rel, entry.is_dir);
        let icon = gtk::Image::from_icon_name(if entry.is_dir {
            "folder-symbolic"
        } else {
            "text-x-generic-symbolic"
        });
        row.add_prefix(&icon);
        let mut subtitle = if entry.is_dir {
            "Folder".to_string()
        } else {
            human_bytes(entry.size as f64)
        };
        if excluded {
            subtitle.push_str(if explicit.is_some() {
                " \u{2022} excluded by its own rule"
            } else {
                " \u{2022} excluded by a rule"
            });
            row.add_css_class("dim-label");
        } else if explicit.is_some() {
            subtitle.push_str(" \u{2022} included by its own rule");
        }
        row.set_subtitle(&subtitle);

        let button = match (explicit, s.mode, excluded) {
            (Some(_), _, _) => gtk::Button::with_label("Remove Rule"),
            (None, FilterMode::Exclude, false) => gtk::Button::with_label("Exclude"),
            (None, FilterMode::Include, true) => gtk::Button::with_label("Include"),
            (None, FilterMode::Include, false) => gtk::Button::with_label("Exclude"),
            (None, FilterMode::Exclude, true) => gtk::Button::with_label("Include Anyway"),
        };
        button.set_valign(gtk::Align::Center);
        if button.label().as_deref() == Some("Exclude") {
            button.add_css_class("destructive-action");
        }
        {
            let (state, w) = (state.clone(), w.clone());
            let (rel, is_dir, label) = (
                rel.clone(),
                entry.is_dir,
                button.label().unwrap_or_default().to_string(),
            );
            button.connect_clicked(move |_| {
                {
                    let mut s = state.borrow_mut();
                    if let Some(idx) = s.rule_for(&rel, is_dir) {
                        s.rules.remove(idx);
                    } else {
                        let include = label.starts_with("Include");
                        let rule = match (include, is_dir) {
                            (false, true) => FilterRule::exclude_folder(&rel),
                            (false, false) => FilterRule::exclude_file(&rel),
                            (true, true) => FilterRule::include_folder(&rel),
                            (true, false) => FilterRule::include_file(&rel),
                        };
                        // Exceptions to the mode's default (include in exclude mode, exclude
                        // in include mode) go first so they win over broader rules.
                        let exception = include == (s.mode == FilterMode::Exclude);
                        if exception {
                            s.rules.insert(0, rule);
                        } else {
                            s.rules.push(rule);
                        }
                    }
                }
                refresh_rules(&state, &w);
                render_entries(&state, &w);
            });
        }
        row.add_suffix(&button);
        if entry.is_dir {
            let open = gtk::Button::from_icon_name("go-next-symbolic");
            open.set_valign(gtk::Align::Center);
            open.add_css_class("flat");
            open.set_tooltip_text(Some("Open folder"));
            let (state, w2, name) = (state.clone(), w.clone(), entry.name.clone());
            open.connect_clicked(move |_| {
                {
                    let mut s = state.borrow_mut();
                    s.cwd = s.rel(&name);
                }
                load_listing(&state, &w2);
            });
            row.add_suffix(&open);
            row.set_activatable_widget(Some(&open));
        }
        w.entries.append(&row);
    }
    if s.entries.is_empty() {
        let l = ui::dim_label("This folder is empty.");
        l.set_margin_top(12);
        l.set_margin_bottom(12);
        l.set_halign(gtk::Align::Center);
        w.entries.append(&l);
    }
}

fn refresh_rules(state: &Shared, w: &Rc<Widgets>) {
    ui::clear_list(&w.rules);
    let s = state.borrow();
    let n = s.rules.len();
    for (i, rule) in s.rules.iter().enumerate() {
        let row = adw::ActionRow::builder()
            .title(gtk::glib::markup_escape_text(&rule.describe()).as_str())
            .subtitle(gtk::glib::markup_escape_text(&rule.line()).as_str())
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(
            if rule.action == Action::Exclude {
                "list-remove-symbolic"
            } else {
                "list-add-symbolic"
            },
        ));
        for (icon, tip, delta) in [
            ("go-up-symbolic", "Move up (earlier rules win)", -1i32),
            ("go-down-symbolic", "Move down", 1),
        ] {
            let b = gtk::Button::from_icon_name(icon);
            b.set_valign(gtk::Align::Center);
            b.add_css_class("flat");
            b.set_tooltip_text(Some(tip));
            let target = i as i32 + delta;
            b.set_sensitive(target >= 0 && (target as usize) < n);
            let (state, w) = (state.clone(), w.clone());
            b.connect_clicked(move |_| {
                state.borrow_mut().rules.swap(i, target as usize);
                refresh_rules(&state, &w);
                render_entries(&state, &w);
            });
            row.add_suffix(&b);
        }
        let del = gtk::Button::from_icon_name("user-trash-symbolic");
        del.set_valign(gtk::Align::Center);
        del.add_css_class("flat");
        del.set_tooltip_text(Some("Remove rule"));
        {
            let (state, w) = (state.clone(), w.clone());
            del.connect_clicked(move |_| {
                state.borrow_mut().rules.remove(i);
                refresh_rules(&state, &w);
                render_entries(&state, &w);
            });
        }
        row.add_suffix(&del);
        w.rules.append(&row);
    }
    w.text_editor.buffer().set_text(&rules_to_text(&s.rules));
    w.preview.buffer().set_text(&render_filter_file(
        &s.job.id,
        s.mode,
        &s.rules,
        &s.job.check_filename,
    ));
    w.mode_hint.set_label(match s.mode {
        FilterMode::Exclude => "Everything syncs except excluded items.",
        FilterMode::Include => "Only included items sync; everything else is ignored.",
    });
    let _ = &w.win;
}
