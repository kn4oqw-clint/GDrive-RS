//! Guided Google Drive remote setup and re-authorization. rclone runs its standard
//! OAuth flow (browser + loopback redirect) and stores the token in its own config;
//! the app only ever keeps the remote name.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gdrive_sync_core::config::AppConfig;
use gdrive_sync_core::rclone::ProcessHandle;
use gdrive_sync_core::remote::{self, find_auth_url};
use relm4::{adw, gtk};

use crate::app::AppMsg;
use crate::ui;

enum Event {
    Line(String),
    Exit(Option<i32>),
}

/// `reauth = Some(name)` re-authorizes an existing remote; `None` creates a new one.
pub fn open(
    parent: &gtk::Window,
    cfg: &AppConfig,
    reauth: Option<String>,
    tx: relm4::Sender<AppMsg>,
) {
    let title = if reauth.is_some() {
        "Re-authorize Google Drive"
    } else {
        "Google Drive Remotes"
    };
    let (win, _header, content) = ui::dialog_window(parent, title, 640, 620);
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_start(18)
        .margin_end(18)
        .margin_top(18)
        .margin_bottom(18)
        .build();

    let existing = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    existing.add_css_class("boxed-list");
    if reauth.is_none() {
        body.append(&ui::heading("Existing remotes"));
        body.append(&existing);
        let (cfg2, list, tx2, win2) = (cfg.clone(), existing.clone(), tx.clone(), win.clone());
        let cfg3 = cfg.clone();
        let client_note = gtk::Box::new(gtk::Orientation::Vertical, 4);
        client_note.set_visible(false);
        let note = ui::dim_label(
            "Remotes marked \u{201c}shared app ID\u{201d} use rclone\u{2019}s Google client, whose request limits are shared by every rclone user. That can slow syncing. Your own client ID is free and only takes a few minutes to create.",
        );
        note.set_wrap(true);
        client_note.append(&note);
        client_note.append(
            &gtk::LinkButton::builder()
                .label("How to make your own client ID")
                .uri(remote::OWN_CLIENT_ID_DOCS)
                .halign(gtk::Align::Start)
                .build(),
        );
        let note_box = client_note.clone();
        ui::run_blocking(
            move || {
                let remotes = remote::list_remotes(&cfg2);
                // Only whether a client ID is set is read; secrets are not kept.
                let own = remote::own_client_ids(&cfg2).unwrap_or_default();
                (remotes, own)
            },
            move |(r, own)| match r {
                Ok(remotes) if remotes.is_empty() => {
                    list.append(&ui::dim_label("  No remotes configured yet."))
                }
                Ok(remotes) => {
                    for r in remotes {
                        let own_id = own.iter().find(|(n, _)| *n == r.name).map(|(_, o)| *o);
                        let subtitle = match (r.kind.as_str(), own_id) {
                            ("drive", Some(true)) => {
                                "Google Drive \u{b7} own client ID".to_string()
                            }
                            ("drive", Some(false)) => {
                                note_box.set_visible(true);
                                "Google Drive \u{b7} shared app ID (slower)".to_string()
                            }
                            ("drive", None) => "Google Drive".to_string(),
                            (k, _) => k.to_string(),
                        };
                        let row = adw::ActionRow::builder()
                            .title(gtk::glib::markup_escape_text(&r.name).as_str())
                            .subtitle(gtk::glib::markup_escape_text(&subtitle).as_str())
                            .build();
                        if r.kind == "drive" {
                            let c = gtk::Button::builder()
                                .label(if own_id == Some(true) {
                                    "Change Client ID\u{2026}"
                                } else {
                                    "Use Own Client ID\u{2026}"
                                })
                                .valign(gtk::Align::Center)
                                .build();
                            let (tx, cfg, win, name) =
                                (tx2.clone(), cfg3.clone(), win2.clone(), r.name.clone());
                            c.connect_clicked(move |_| {
                                client_id_dialog(&win, &cfg, &name, tx.clone());
                            });
                            row.add_suffix(&c);
                            let b = gtk::Button::builder()
                                .label("Re-authorize")
                                .valign(gtk::Align::Center)
                                .build();
                            let (tx, cfg, win, name) =
                                (tx2.clone(), cfg3.clone(), win2.clone(), r.name.clone());
                            b.connect_clicked(move |_| {
                                win.close();
                                if let Some(parent) = win.transient_for() {
                                    open(&parent, &cfg, Some(name.clone()), tx.clone());
                                }
                            });
                            row.add_suffix(&b);
                        }
                        list.append(&row);
                    }
                }
                Err(e) => list.append(&ui::label(&format!("Could not list remotes: {e:#}"))),
            },
        );
        body.append(&client_note);
        body.append(&ui::heading("Add a Google Drive remote"));
    }

    let explain = ui::label(if reauth.is_some() {
        "Your browser opens for Google sign-in. After you allow access, rclone stores the new token in its own configuration."
    } else {
        "Choose a name, then authorize. Your browser opens for Google sign-in; rclone waits for the confirmation and stores the token in its own configuration (never in this app's settings). The remote gets full Drive access (scope \"drive\"), which two-way sync needs."
    });
    body.append(&explain);
    let name_row = adw::EntryRow::builder()
        .title("Remote name")
        .text(reauth.clone().unwrap_or_else(|| "gdrive".into()))
        .build();
    name_row.set_sensitive(reauth.is_none());
    let name_group = adw::PreferencesGroup::new();
    name_group.add(&name_row);
    body.append(&name_group);

    let start = gtk::Button::builder()
        .label("Authorize in Browser")
        .halign(gtk::Align::Start)
        .build();
    start.add_css_class("suggested-action");
    start.add_css_class("pill");
    let cancel = gtk::Button::builder()
        .label("Cancel Authorization")
        .halign(gtk::Align::Start)
        .visible(false)
        .build();
    let buttons = gtk::Box::builder().spacing(8).build();
    buttons.append(&start);
    buttons.append(&cancel);
    body.append(&buttons);

    let status_box = gtk::Box::builder().spacing(8).build();
    let spinner = gtk::Spinner::new();
    let status = ui::label("");
    status_box.append(&spinner);
    status_box.append(&status);
    body.append(&status_box);
    let link = gtk::LinkButton::builder()
        .label("Open the authorization page")
        .halign(gtk::Align::Start)
        .visible(false)
        .build();
    body.append(&link);
    content.append(
        &gtk::ScrolledWindow::builder()
            .child(&body)
            .vexpand(true)
            .build(),
    );

    let handle: Rc<RefCell<Option<ProcessHandle>>> = Rc::new(RefCell::new(None));
    {
        let handle = handle.clone();
        cancel.connect_clicked(move |_| {
            if let Some(h) = handle.borrow().as_ref() {
                h.cancel();
            }
        });
    }
    {
        let handle = handle.clone();
        win.connect_close_request(move |_| {
            if let Some(h) = handle.borrow().as_ref() {
                h.cancel();
            }
            gtk::glib::Propagation::Proceed
        });
    }
    {
        let cfg = cfg.clone();
        let reauth = reauth.clone();
        start.connect_clicked(move |start| {
            let name = name_row.text().trim().to_string();
            if let Err(e) = remote::validate_remote_name(&name) {
                status.set_label(&e.to_string());
                return;
            }
            let (etx, erx) = async_channel::unbounded::<Event>();
            let etx2 = etx.clone();
            let on_line = move |l: String| {
                let _ = etx.send_blocking(Event::Line(l));
            };
            let on_exit = move |c| {
                let _ = etx2.send_blocking(Event::Exit(c));
            };
            let spawned = match &reauth {
                Some(_) => remote::start_reauthorization(&cfg, &name, on_line, on_exit),
                None => remote::start_drive_authorization(&cfg, &name, on_line, on_exit),
            };
            match spawned {
                Ok(h) => *handle.borrow_mut() = Some(h),
                Err(e) => {
                    status.set_label(&format!("Could not start rclone: {e:#}"));
                    return;
                }
            }
            start.set_sensitive(false);
            cancel.set_visible(true);
            spinner.start();
            status.set_label("Waiting for you to sign in to Google in your browser...");
            let (status, spinner, link, start, cancel, tx, name) = (
                status.clone(),
                spinner.clone(),
                link.clone(),
                start.clone(),
                cancel.clone(),
                tx.clone(),
                name.clone(),
            );
            gtk::glib::spawn_future_local(async move {
                let mut last_error = String::new();
                let mut code = None;
                while let Ok(ev) = erx.recv().await {
                    match ev {
                        Event::Line(l) => {
                            if let Some(url) = find_auth_url(&l) {
                                link.set_uri(&url);
                                link.set_visible(true);
                            }
                            if l.contains("ERROR") || l.contains("Failed") {
                                last_error = l.clone();
                            }
                        }
                        Event::Exit(c) => {
                            code = Some(c);
                            break;
                        }
                    }
                }
                spinner.stop();
                cancel.set_visible(false);
                link.set_visible(false);
                match code.flatten() {
                    Some(0) => {
                        status.set_label(&format!(
                            "Remote \"{name}\" is authorized. You can close this window."
                        ));
                        tx.emit(AppMsg::RemoteAuthorized(name.clone()));
                    }
                    other => {
                        status.set_label(&format!(
                            "Authorization did not complete ({}). {last_error}",
                            other
                                .map(|c| format!("exit code {c}"))
                                .unwrap_or_else(|| "cancelled".into())
                        ));
                        start.set_sensitive(true);
                    }
                }
            });
        });
    }
    win.present();
}

/// Set a Drive remote's own OAuth client ID and secret, then reconnect so Google
/// issues a token for that client. The secret field is masked and the secret is
/// never logged or shown again.
fn client_id_dialog(parent: &adw::Window, cfg: &AppConfig, name: &str, tx: relm4::Sender<AppMsg>) {
    let (win, header, content) = ui::dialog_window(parent, "Own Google Client ID", 520, 420);
    let save = gtk::Button::with_label("Save and Reconnect");
    save.add_css_class("suggested-action");
    header.pack_end(&save);
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_start(18)
        .margin_end(18)
        .margin_top(18)
        .margin_bottom(18)
        .build();
    let intro = ui::label(&format!(
        "Paste the OAuth client ID and secret you created in Google Cloud for \u{201c}{name}\u{201d}. After saving, your browser opens to reconnect the account."
    ));
    intro.set_wrap(true);
    body.append(&intro);
    body.append(
        &gtk::LinkButton::builder()
            .label("How to make your own client ID")
            .uri(remote::OWN_CLIENT_ID_DOCS)
            .halign(gtk::Align::Start)
            .build(),
    );
    let id_row = adw::EntryRow::builder().title("Client ID").build();
    let secret_row = adw::PasswordEntryRow::builder()
        .title("Client secret")
        .build();
    let group = adw::PreferencesGroup::new();
    group.add(&id_row);
    group.add(&secret_row);
    body.append(&group);
    let error = ui::label("");
    error.add_css_class("error");
    error.set_wrap(true);
    error.set_visible(false);
    body.append(&error);
    content.append(&body);
    let (cfg, name, parent) = (cfg.clone(), name.to_string(), parent.clone());
    let win2 = win.clone();
    save.connect_clicked(move |b| {
        let id = id_row.text().to_string();
        let secret = secret_row.text().to_string();
        if let Err(e) = remote::validate_client_credentials(&id, &secret) {
            error.set_label(&format!("{e:#}"));
            error.set_visible(true);
            return;
        }
        b.set_sensitive(false);
        let (cfg2, name2) = (cfg.clone(), name.clone());
        let (cfg3, name3, tx, win, parent, error, b) = (
            cfg.clone(),
            name.clone(),
            tx.clone(),
            win2.clone(),
            parent.clone(),
            error.clone(),
            b.clone(),
        );
        ui::run_blocking(
            move || remote::set_own_client_id(&cfg2, &name2, &id, &secret),
            move |r| match r {
                Ok(()) => {
                    win.close();
                    let top = parent.transient_for();
                    parent.close();
                    if let Some(top) = top {
                        open(&top, &cfg3, Some(name3), tx);
                    }
                }
                Err(e) => {
                    error.set_label(&format!("Could not save the client ID: {e:#}"));
                    error.set_visible(true);
                    b.set_sensitive(true);
                }
            },
        );
    });
    win.present();
}
