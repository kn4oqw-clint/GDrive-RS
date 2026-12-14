//! Guided Google Drive remote setup, re-authorization, OAuth client changes and
//! removal. rclone runs its standard OAuth flow (browser + loopback redirect) and
//! stores the token and client in its own config; the app only ever keeps the
//! remote name.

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

/// What the window does.
#[derive(Debug, Clone)]
pub enum Mode {
    /// List remotes and add a new one.
    New,
    /// Sign in again with the remote's current OAuth client.
    Reauth(String),
    /// Store a new OAuth client on the remote, then sign in with it.
    ChangeClient(String),
}

pub fn open(parent: &gtk::Window, cfg: &AppConfig, mode: Mode, tx: relm4::Sender<AppMsg>) {
    // `reauth` is the existing remote being worked on, if any.
    let (reauth, change_client) = match &mode {
        Mode::New => (None, false),
        Mode::Reauth(n) => (Some(n.clone()), false),
        Mode::ChangeClient(n) => (Some(n.clone()), true),
    };
    let title = match mode {
        Mode::New => "Google Drive Remotes",
        Mode::Reauth(_) => "Re-authorize Google Drive",
        Mode::ChangeClient(_) => "Change Google OAuth Client",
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
        ui::run_blocking(
            move || remote::list_remotes(&cfg2),
            move |r| match r {
                Ok(remotes) if remotes.is_empty() => {
                    list.append(&ui::dim_label("  No remotes configured yet."))
                }
                Ok(remotes) => {
                    for r in remotes {
                        let row = adw::ActionRow::builder()
                            .title(gtk::glib::markup_escape_text(&r.name).as_str())
                            .subtitle(&r.kind)
                            .build();
                        if r.kind == "drive" {
                            let reopen = |label: &str, mode: Mode| {
                                let b = gtk::Button::builder()
                                    .label(label)
                                    .valign(gtk::Align::Center)
                                    .build();
                                let (tx, cfg, win) = (tx2.clone(), cfg3.clone(), win2.clone());
                                b.connect_clicked(move |_| {
                                    win.close();
                                    if let Some(parent) = win.transient_for() {
                                        open(&parent, &cfg, mode.clone(), tx.clone());
                                    }
                                });
                                b
                            };
                            row.add_suffix(&reopen("Re-authorize", Mode::Reauth(r.name.clone())));
                            row.add_suffix(&reopen(
                                "Change Client...",
                                Mode::ChangeClient(r.name.clone()),
                            ));
                        }
                        let del = gtk::Button::builder()
                            .icon_name("user-trash-symbolic")
                            .tooltip_text("Delete remote")
                            .valign(gtk::Align::Center)
                            .build();
                        del.add_css_class("flat");
                        let users = remote::jobs_using_remote(&cfg3, &r.name);
                        if !users.is_empty() {
                            del.set_sensitive(false);
                            del.set_tooltip_text(Some(&format!(
                                "Used by {}; delete or change those jobs first",
                                users.join(", ")
                            )));
                        }
                        {
                            let (tx, cfg, win, name) =
                                (tx2.clone(), cfg3.clone(), win2.clone(), r.name.clone());
                            del.connect_clicked(move |_| {
                                let (tx, cfg, win2, name2) =
                                    (tx.clone(), cfg.clone(), win.clone(), name.clone());
                                ui::confirm(
                                    &win,
                                    &format!("Delete remote \"{name}\"?"),
                                    "It is removed from rclone's configuration, with its sign-in token and OAuth client. No files are deleted, locally or on Google Drive.",
                                    "Delete Remote",
                                    true,
                                    move || {
                                        let (c, n) = (cfg.clone(), name2.clone());
                                        let (tx, cfg, win) = (tx.clone(), cfg.clone(), win2.clone());
                                        ui::run_blocking(
                                            move || remote::delete_remote(&c, &n),
                                            move |r| match r {
                                                Ok(()) => {
                                                    // Reopen to refresh the list.
                                                    win.close();
                                                    if let Some(parent) = win.transient_for() {
                                                        open(&parent, &cfg, Mode::New, tx);
                                                    }
                                                }
                                                Err(e) => ui::error_dialog(
                                                    &win,
                                                    "Could not delete the remote",
                                                    &format!("{e:#}"),
                                                ),
                                            },
                                        );
                                    },
                                );
                            });
                        }
                        row.add_suffix(&del);
                        list.append(&row);
                    }
                }
                Err(e) => list.append(&ui::label(&format!("Could not list remotes: {e:#}"))),
            },
        );
        body.append(&ui::heading("Add a Google Drive remote"));
    }

    let explain = ui::label(if change_client {
        "Enter the new client's ID and secret, then authorize. rclone stores them on this remote, and your browser opens to sign in again, because Google tokens only work with the client that issued them. Until that sign-in completes, syncs with this remote fail."
    } else if reauth.is_some() {
        "Your browser opens for Google sign-in. After you allow access, rclone stores the new token in its own configuration."
    } else {
        "Choose a name, then authorize. Your browser opens for Google sign-in; rclone waits for the confirmation and stores the token in its own configuration (never in this app's settings). The remote gets full Drive access (scope \"drive\"), which bisync needs."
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

    // Required for new remotes: rclone's shared OAuth client is rate-limited by Google.
    let client_id_row = adw::EntryRow::builder().title("Client ID").build();
    let client_secret_row = adw::PasswordEntryRow::builder()
        .title("Client secret")
        .build();
    if reauth.is_none() || change_client {
        let client_group = adw::PreferencesGroup::builder()
            .title("Google OAuth client (required)")
            .description("Create a Desktop app OAuth client in the Google Cloud console, with the Google Drive API enabled and the consent screen published. rclone's shared client is rate-limited by Google, so your own is required. Both values are stored only in rclone's configuration.")
            .build();
        client_group.add(&client_id_row);
        client_group.add(&client_secret_row);
        body.append(&client_group);
    }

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
    let (out_scroll, out_view) = ui::text_view(120);
    let out_exp = gtk::Expander::builder()
        .label("rclone output")
        .child(&out_scroll)
        .build();
    body.append(&out_exp);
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
            let client = if reauth.is_none() || change_client {
                match remote::OAuthClient::from_fields(
                    &client_id_row.text(),
                    &client_secret_row.text(),
                ) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        status.set_label(&e.to_string());
                        return;
                    }
                }
            } else {
                None
            };
            let (etx, erx) = async_channel::unbounded::<Event>();
            let etx2 = etx.clone();
            let on_line = move |l: String| {
                let _ = etx.send_blocking(Event::Line(l));
            };
            let on_exit = move |c| {
                let _ = etx2.send_blocking(Event::Exit(c));
            };
            if let (true, Some(c)) = (change_client, &client) {
                if let Err(e) = remote::set_oauth_client(&cfg, &name, c) {
                    status.set_label(&format!("Could not store the new client: {e:#}"));
                    return;
                }
            }
            let spawned = match (&reauth, &client) {
                (Some(_), _) | (None, None) => {
                    remote::start_reauthorization(&cfg, &name, on_line, on_exit)
                }
                (None, Some(client)) => {
                    remote::start_drive_authorization(&cfg, &name, client, on_line, on_exit)
                }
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
            let (status, spinner, link, out_view, start, cancel, tx, name) = (
                status.clone(),
                spinner.clone(),
                link.clone(),
                out_view.clone(),
                start.clone(),
                cancel.clone(),
                tx.clone(),
                name.clone(),
            );
            gtk::glib::spawn_future_local(async move {
                let buffer = out_view.buffer();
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
                            let mut end = buffer.end_iter();
                            buffer.insert(&mut end, &format!("{l}\n"));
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
