//! Choose folders: the inventory tree with checkboxes, used for the first sync of a
//! job (step 2 of 3) and later as the Exclusions editor. A check means included,
//! blank excluded, a dash mixed. Toggling a folder applies to everything below it,
//! loaded or not. Unticked items become the job's existing filter rules.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gdrive_sync_core::filters::{FilterMatcher, FilterMode, FilterRule};
use gdrive_sync_core::inventory::{
    import_rules, merge_rules, mismatches, parent_of, Check, Inventory, Phase, Selection, Totals,
};
use gdrive_sync_core::rc::human_bytes;
use gdrive_sync_core::Job;
use relm4::{adw, gtk};

use crate::app::AppMsg;
use crate::inventory::InvEvent;
use crate::ui;

/// One job's picks and inventory. Kept when the user leaves the page, so Back and
/// returning later find the same draft.
pub struct Draft {
    pub job_id: String,
    pub inv: Inventory,
    pub sel: Selection,
    pub kept: Vec<FilterRule>,
    pub exact: bool,
    pub mode: FilterMode,
    pub check_filename: String,
    pub generation: u64,
    /// First sync (step 2 of 3) rather than the Exclusions editor.
    pub first: bool,
    patterns: FilterMatcher,
}

impl Draft {
    pub fn from_job(job: &Job, first: bool) -> Self {
        let imp = import_rules(job.filter_mode, &job.rules);
        let patterns = FilterMatcher::new(FilterMode::Exclude, &imp.kept, &job.check_filename);
        Draft {
            job_id: job.id.clone(),
            inv: Inventory::new(),
            sel: imp.selection,
            kept: imp.kept,
            exact: imp.exact,
            mode: job.filter_mode,
            check_filename: job.check_filename.clone(),
            generation: 0,
            first,
            patterns,
        }
    }

    pub fn rules(&self) -> Vec<FilterRule> {
        merge_rules(&self.kept, &self.sel)
    }

    /// Paths where the rules would not match the tree; empty when they agree.
    pub fn verify(&self) -> Vec<String> {
        mismatches(
            &self.inv,
            &self.sel,
            self.mode,
            &self.rules(),
            &self.kept,
            &self.check_filename,
        )
    }

    fn hidden(&self, path: &str) -> bool {
        path == self.check_filename
    }

    fn left_out(&self, path: &str, is_dir: bool) -> bool {
        self.patterns.is_excluded(path, is_dir)
    }

    /// What the current choice syncs, over the files listed so far.
    pub fn totals(&self) -> Totals {
        self.inv
            .totals(&self.sel, |p, d| self.left_out(p, d), |p| self.hidden(p))
    }

    /// Folder listing finished on Drive (the tree is complete enough to choose from).
    pub fn folders_ready(&self) -> bool {
        matches!(self.inv.remote_dirs, Phase::Done | Phase::Missing)
            && self.inv.local_dirs.finished()
    }

    fn apply(&mut self, ev: InvEvent) -> Vec<String> {
        let mut created = Vec::new();
        match ev {
            InvEvent::Dirs(side, dirs) => {
                for d in dirs {
                    created.extend(self.inv.add_dir(side, &d));
                }
            }
            InvEvent::Files(side, files) => {
                for f in files {
                    created.extend(self.inv.add_file(side, &f.path, f.size, f.native_doc));
                }
            }
            InvEvent::FolderError(path, msg) => self.inv.set_error(&path, &msg),
            InvEvent::Phase(side, files, phase) => self.inv.set_phase(side, files, phase),
        }
        created
    }
}

fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn count_text(files: u64) -> String {
    format!("{} file{}", group(files), if files == 1 { "" } else { "s" })
}

fn files_text(files: u64, bytes: u64) -> String {
    format!(
        "{} file{}, {}",
        group(files),
        if files == 1 { "" } else { "s" },
        human_bytes(bytes as f64)
    )
}

/// One expanded folder's child store, with a mirror of its paths for sorted inserts.
type Shown = (gtk::glib::WeakRef<gtk::gio::ListStore>, Vec<String>);

struct Inner {
    title: gtk::Label,
    subtitle: gtk::Label,
    local_row: adw::ActionRow,
    remote_row: adw::ActionRow,
    spinner: gtk::Spinner,
    status: gtk::Label,
    error_box: gtk::Box,
    error_label: gtk::Label,
    warn: gtk::Label,
    search: gtk::SearchEntry,
    list: gtk::ListView,
    summary: gtk::Label,
    back: gtk::Button,
    confirm: gtk::Button,
    draft: RefCell<Option<Draft>>,
    others: RefCell<HashMap<String, Draft>>,
    stores: RefCell<HashMap<String, Shown>>,
    items: RefCell<Vec<gtk::glib::WeakRef<gtk::ListItem>>>,
    tree: RefCell<Option<gtk::SingleSelection>>,
    filling: Cell<bool>,
    /// When the summary was last recounted while names were loading.
    summed_at: Cell<Option<std::time::Instant>>,
}

#[derive(Clone)]
pub struct ChoosePage {
    pub root: gtk::Box,
    inner: Rc<Inner>,
}

struct Parts {
    expander: gtk::TreeExpander,
    check: gtk::CheckButton,
    icon: gtk::Image,
    name: gtk::Label,
    tag: gtk::Label,
    count: gtk::Label,
    size: gtk::Label,
}

fn parts(item: &gtk::ListItem) -> Option<Parts> {
    let expander = item.child()?.downcast::<gtk::TreeExpander>().ok()?;
    let row = expander.child()?;
    let check = row.first_child()?.downcast::<gtk::CheckButton>().ok()?;
    let icon = check.next_sibling()?.downcast::<gtk::Image>().ok()?;
    let name = icon.next_sibling()?.downcast::<gtk::Label>().ok()?;
    let tag = name.next_sibling()?.downcast::<gtk::Label>().ok()?;
    let count = tag.next_sibling()?.downcast::<gtk::Label>().ok()?;
    let size = count.next_sibling()?.downcast::<gtk::Label>().ok()?;
    Some(Parts {
        expander,
        check,
        icon,
        name,
        tag,
        count,
        size,
    })
}

/// Column widths in characters, shared by the header and every row so they line up.
const TAG_CHARS: i32 = 20;
const COUNT_CHARS: i32 = 13;
const SIZE_CHARS: i32 = 9;

fn column(chars: i32, xalign: f32) -> gtk::Label {
    let l = ui::dim_label("");
    l.add_css_class("caption");
    l.add_css_class("inventory-column");
    l.set_width_chars(chars);
    l.set_max_width_chars(chars);
    l.set_xalign(xalign);
    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    l
}

/// The path an item shows, and whether it is a tree row (not a search result).
fn item_path(obj: &gtk::glib::Object) -> Option<(String, Option<gtk::TreeListRow>)> {
    if let Some(row) = obj.downcast_ref::<gtk::TreeListRow>() {
        let s = row.item()?.downcast::<gtk::StringObject>().ok()?;
        return Some((s.string().to_string(), Some(row.clone())));
    }
    let s = obj.downcast_ref::<gtk::StringObject>()?;
    Some((s.string().to_string(), None))
}

impl ChoosePage {
    pub fn new(tx: &relm4::Sender<AppMsg>) -> Self {
        let icon = gtk::Image::builder()
            .icon_name("folder-symbolic")
            .pixel_size(48)
            .build();
        icon.add_css_class("accent");
        let title = gtk::Label::builder()
            .xalign(0.0)
            .label("Choose folders")
            .build();
        title.add_css_class("title-1");
        let subtitle = ui::dim_label("");
        let titles = gtk::Box::new(gtk::Orientation::Vertical, 2);
        titles.set_valign(gtk::Align::Center);
        titles.append(&title);
        titles.append(&subtitle);
        let head = gtk::Box::builder().spacing(16).build();
        head.append(&icon);
        head.append(&titles);

        let local_row = adw::ActionRow::builder().title("Local destination").build();
        local_row.add_prefix(&gtk::Image::from_icon_name("computer-symbolic"));
        let remote_row = adw::ActionRow::builder()
            .title("Remote (Google Drive)")
            .build();
        remote_row.add_prefix(&gtk::Image::from_icon_name("folder-remote-symbolic"));
        let paths = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .build();
        paths.add_css_class("boxed-list");
        paths.append(&local_row);
        paths.append(&remote_row);

        let spinner = gtk::Spinner::new();
        let status = ui::dim_label("");
        status.set_wrap(true);
        let status_box = gtk::Box::builder().spacing(8).build();
        status_box.append(&spinner);
        status_box.append(&status);

        let error_label = ui::label("");
        error_label.set_wrap(true);
        error_label.set_hexpand(true);
        let retry = gtk::Button::with_label("Try Again");
        retry.add_css_class("pill");
        retry.set_valign(gtk::Align::Center);
        let error_box = gtk::Box::builder().spacing(12).visible(false).build();
        error_box.add_css_class("alert-box");
        error_box.add_css_class("error");
        error_box.add_css_class("compact");
        let err_icon = gtk::Image::from_icon_name("dialog-error-symbolic");
        error_box.append(&err_icon);
        error_box.append(&error_label);
        error_box.append(&retry);

        let warn = ui::label("");
        warn.set_wrap(true);
        warn.add_css_class("caption");
        warn.set_visible(false);

        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search folders and files")
            .build();

        let factory = gtk::SignalListItemFactory::new();
        let list = gtk::ListView::builder()
            .factory(&factory)
            .single_click_activate(false)
            .build();
        list.add_css_class("inventory-list");
        list.update_property(&[gtk::accessible::Property::Label("Folders to sync")]);
        let scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .min_content_height(240)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        frame.add_css_class("card");
        frame.add_css_class("inventory-frame");
        frame.set_overflow(gtk::Overflow::Hidden);
        let header = gtk::Box::builder().spacing(10).build();
        header.add_css_class("inventory-header");
        let head_name = column(0, 0.0);
        head_name.set_label("Name");
        head_name.set_max_width_chars(-1);
        head_name.set_hexpand(true);
        let head_tag = column(TAG_CHARS, 0.0);
        head_tag.set_label("Where");
        let head_count = column(COUNT_CHARS, 1.0);
        head_count.set_label("Files");
        let head_size = column(SIZE_CHARS, 1.0);
        head_size.set_label("Size");
        for l in [&head_name, &head_tag, &head_count, &head_size] {
            header.append(l);
        }
        header.set_accessible_role(gtk::AccessibleRole::Presentation);
        frame.append(&header);
        frame.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        frame.append(&scroller);

        let note = ui::dim_label("Unchecked folders stay where they are and won\u{2019}t sync.");
        let summary = ui::label("");
        summary.set_wrap(true);
        summary.set_use_markup(true);
        summary.add_css_class("selection-summary");

        let advanced = gtk::Button::with_label("Advanced Rules\u{2026}");
        advanced.add_css_class("flat");
        let back = gtk::Button::with_label("Back");
        back.add_css_class("pill");
        let confirm = gtk::Button::with_label("Prepare Preview");
        confirm.add_css_class("pill");
        confirm.add_css_class("suggested-action");
        let spacer = gtk::Box::builder().hexpand(true).build();
        let buttons = gtk::Box::builder().spacing(12).build();
        buttons.append(&advanced);
        buttons.append(&spacer);
        buttons.append(&back);
        buttons.append(&confirm);

        let page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(14)
            .margin_top(24)
            .margin_bottom(18)
            .margin_start(24)
            .margin_end(24)
            .build();
        for w in [
            head.upcast_ref::<gtk::Widget>(),
            paths.upcast_ref(),
            status_box.upcast_ref(),
            error_box.upcast_ref(),
            warn.upcast_ref(),
            search.upcast_ref(),
            frame.upcast_ref(),
            note.upcast_ref(),
            summary.upcast_ref(),
            buttons.upcast_ref(),
        ] {
            page.append(w);
        }
        let clamp = adw::Clamp::builder()
            .maximum_size(900)
            .child(&page)
            .vexpand(true)
            .build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&clamp);

        let inner = Rc::new(Inner {
            title,
            subtitle,
            local_row,
            remote_row,
            spinner,
            status,
            error_box,
            error_label,
            warn,
            search,
            list,
            summary,
            back,
            confirm,
            draft: RefCell::new(None),
            others: RefCell::new(HashMap::new()),
            stores: RefCell::new(HashMap::new()),
            items: RefCell::new(Vec::new()),
            tree: RefCell::new(None),
            filling: Cell::new(false),
            summed_at: Cell::new(None),
        });

        {
            let weak = Rc::downgrade(&inner);
            factory.connect_setup(move |_, obj| {
                let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let check = gtk::CheckButton::new();
                check.set_focusable(false);
                check.set_valign(gtk::Align::Center);
                let icon = gtk::Image::new();
                let name = gtk::Label::builder()
                    .xalign(0.0)
                    .hexpand(true)
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .build();
                let tag = column(TAG_CHARS, 0.0);
                let count = column(COUNT_CHARS, 1.0);
                let size = column(SIZE_CHARS, 1.0);
                let row = gtk::Box::builder().spacing(10).build();
                row.add_css_class("inventory-row");
                row.append(&check);
                row.append(&icon);
                row.append(&name);
                row.append(&tag);
                row.append(&count);
                row.append(&size);
                let expander = gtk::TreeExpander::new();
                expander.set_child(Some(&row));
                item.set_child(Some(&expander));
                let (weak2, witem) = (weak.clone(), item.downgrade());
                check.connect_toggled(move |_| {
                    let (Some(inner), Some(item)) = (weak2.upgrade(), witem.upgrade()) else {
                        return;
                    };
                    if inner.filling.get() {
                        return;
                    }
                    if let Some((path, _)) = item.item().and_then(|o| item_path(&o)) {
                        inner.toggle(&path);
                    }
                });
                if let Some(inner) = weak.upgrade() {
                    inner.items.borrow_mut().push(item.downgrade());
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            factory.connect_bind(move |_, obj| {
                let (Some(inner), Some(item)) =
                    (weak.upgrade(), obj.downcast_ref::<gtk::ListItem>())
                else {
                    return;
                };
                inner.fill(item);
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            keys.connect_key_pressed(move |_, key, _, _| {
                let Some(inner) = weak.upgrade() else {
                    return gtk::glib::Propagation::Proceed;
                };
                let Some(obj) = inner
                    .list
                    .model()
                    .and_downcast::<gtk::SingleSelection>()
                    .and_then(|s| s.selected_item())
                else {
                    return gtk::glib::Propagation::Proceed;
                };
                let Some((path, row)) = item_path(&obj) else {
                    return gtk::glib::Propagation::Proceed;
                };
                match key {
                    gtk::gdk::Key::space => {
                        inner.toggle(&path);
                        gtk::glib::Propagation::Stop
                    }
                    gtk::gdk::Key::Right | gtk::gdk::Key::plus => {
                        if let Some(r) = row {
                            r.set_expanded(true);
                        }
                        gtk::glib::Propagation::Stop
                    }
                    gtk::gdk::Key::Left | gtk::gdk::Key::minus => {
                        if let Some(r) = row {
                            if r.is_expanded() {
                                r.set_expanded(false);
                            } else if let Some(p) = r.parent() {
                                let pos = p.position();
                                if let Some(sel) = inner.tree.borrow().as_ref() {
                                    sel.set_selected(pos);
                                }
                                let _ = inner.list.activate_action(
                                    "list.scroll-to-item",
                                    Some(&pos.to_variant()),
                                );
                            }
                        }
                        gtk::glib::Propagation::Stop
                    }
                    _ => gtk::glib::Propagation::Proceed,
                }
            });
            inner.list.add_controller(keys);
        }
        inner.list.connect_activate(|list, pos| {
            if let Some(row) = list
                .model()
                .and_then(|m| m.item(pos))
                .and_downcast::<gtk::TreeListRow>()
            {
                row.set_expanded(!row.is_expanded());
            }
        });
        {
            let weak = Rc::downgrade(&inner);
            inner.search.connect_search_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.apply_search();
                }
            });
        }
        let id_of = {
            let weak: Weak<Inner> = Rc::downgrade(&inner);
            move || {
                weak.upgrade()
                    .and_then(|i| i.draft.borrow().as_ref().map(|d| d.job_id.clone()))
                    .unwrap_or_default()
            }
        };
        {
            let (tx, id_of) = (tx.clone(), id_of.clone());
            inner
                .confirm
                .connect_clicked(move |_| tx.emit(AppMsg::ChooseConfirm(id_of())));
        }
        {
            let (tx, id_of) = (tx.clone(), id_of.clone());
            inner
                .back
                .connect_clicked(move |_| tx.emit(AppMsg::ChooseBack(id_of())));
        }
        {
            let (tx, id_of) = (tx.clone(), id_of.clone());
            retry.connect_clicked(move |_| tx.emit(AppMsg::ChooseRefresh(id_of())));
        }
        {
            let tx = tx.clone();
            advanced.connect_clicked(move |_| tx.emit(AppMsg::ChooseAdvanced(id_of())));
        }
        ChoosePage { root, inner }
    }

    /// Show a job's draft (kept from before, or read from its rules), with a new
    /// loading generation. The caller starts the loader for that generation.
    pub fn open(&self, job: &Job, first: bool, generation: u64) {
        let inner = &self.inner;
        let current = inner.draft.borrow().as_ref().map(|d| d.job_id.clone());
        if current.as_deref() != Some(job.id.as_str()) {
            if let Some(d) = inner.draft.borrow_mut().take() {
                inner.others.borrow_mut().insert(d.job_id.clone(), d);
            }
            let d = inner
                .others
                .borrow_mut()
                .remove(&job.id)
                .unwrap_or_else(|| Draft::from_job(job, first));
            *inner.draft.borrow_mut() = Some(d);
            inner.search.set_text("");
            inner.rebuild();
        }
        if let Some(d) = inner.draft.borrow_mut().as_mut() {
            d.generation = generation;
            d.first = first;
        }
        inner.subtitle.set_label(&if first {
            format!("{} \u{b7} Step 2 of 3", job.display_label())
        } else {
            format!("{} \u{b7} What syncs", job.display_label())
        });
        inner.title.set_label(if first {
            "Choose folders"
        } else {
            "Choose what syncs"
        });
        inner.local_row.set_subtitle(&gtk::glib::markup_escape_text(
            &job.local_path.display().to_string(),
        ));
        inner
            .remote_row
            .set_subtitle(&gtk::glib::markup_escape_text(&job.remote_spec()));
        inner.back.set_label(if first { "Back" } else { "Cancel" });
        inner.refresh_status();
        inner.refresh_summary();
    }

    /// Apply a loader event. Events from an older generation are ignored.
    pub fn apply(&self, id: &str, generation: u64, ev: InvEvent) {
        let inner = &self.inner;
        let phase_changed = matches!(ev, InvEvent::Phase(..));
        let created = {
            let mut cur = inner.draft.borrow_mut();
            match cur.as_mut() {
                Some(d) if d.job_id == id => {
                    if d.generation != generation {
                        return;
                    }
                    Some(d.apply(ev))
                }
                _ => {
                    if let Some(d) = inner.others.borrow_mut().get_mut(id) {
                        if d.generation == generation {
                            d.apply(ev);
                        }
                    }
                    None
                }
            }
        };
        if let Some(created) = created {
            inner.insert(&created);
            inner.refresh_rows();
            inner.refresh_status();
            // Recount the summary as names arrive, at most a few times a second; always
            // when a listing starts or ends.
            let due = inner
                .summed_at
                .get()
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(400));
            if phase_changed || due {
                inner.refresh_summary();
            }
        }
    }

    pub fn is_first(&self, id: &str) -> bool {
        self.with(id, |d| d.first).unwrap_or(false)
    }

    /// Run f on a job's draft, current or kept.
    pub fn with<T>(&self, id: &str, f: impl FnOnce(&Draft) -> T) -> Option<T> {
        if let Some(d) = self
            .inner
            .draft
            .borrow()
            .as_ref()
            .filter(|d| d.job_id == id)
        {
            return Some(f(d));
        }
        self.inner.others.borrow().get(id).map(f)
    }

    /// Forget a job's draft (saved, replaced by advanced rules, or job deleted).
    pub fn discard(&self, id: &str) {
        self.inner.others.borrow_mut().remove(id);
        let is_current = self
            .inner
            .draft
            .borrow()
            .as_ref()
            .is_some_and(|d| d.job_id == id);
        if is_current {
            *self.inner.draft.borrow_mut() = None;
            self.inner.rebuild();
        }
    }

    /// Keyboard focus to the tree.
    pub fn focus(&self) {
        self.inner.list.grab_focus();
    }
}

impl Inner {
    fn make_store(&self, d: &Draft, path: &str) -> gtk::gio::ListStore {
        let store = gtk::gio::ListStore::new::<gtk::StringObject>();
        let kids: Vec<String> = d
            .inv
            .children(path)
            .into_iter()
            .filter(|c| !d.hidden(c))
            .collect();
        for c in &kids {
            store.append(&gtk::StringObject::new(c));
        }
        self.stores
            .borrow_mut()
            .insert(path.to_string(), (store.downgrade(), kids));
        store
    }

    /// New tree models for the current draft. Expansion resets only when switching jobs.
    fn rebuild(self: &Rc<Self>) {
        self.stores.borrow_mut().clear();
        let root = match self.draft.borrow().as_ref() {
            Some(d) => self.make_store(d, ""),
            None => gtk::gio::ListStore::new::<gtk::StringObject>(),
        };
        let weak = Rc::downgrade(self);
        let model = gtk::TreeListModel::new(root, false, false, move |obj| {
            let inner = weak.upgrade()?;
            let path = obj
                .downcast_ref::<gtk::StringObject>()?
                .string()
                .to_string();
            let d = inner.draft.borrow();
            let d = d.as_ref()?;
            if !d.inv.node(&path).is_some_and(|n| n.is_dir) {
                return None;
            }
            Some(inner.make_store(d, &path).upcast())
        });
        let sel = gtk::SingleSelection::new(Some(model));
        // No row starts selected: an autoselected row would drag the view along as
        // folders load in above it. Arrow keys select as they move.
        sel.set_autoselect(false);
        sel.set_can_unselect(true);
        sel.set_selected(gtk::INVALID_LIST_POSITION);
        self.list.set_model(Some(&sel));
        *self.tree.borrow_mut() = Some(sel);
    }

    /// Put newly listed paths into the tree where their parent is already shown.
    fn insert(&self, created: &[String]) {
        // GTK may call back into the tree model (and so into make_store) while a
        // store changes, so collect the changes first and apply them with no borrows held.
        let mut pending = Vec::new();
        {
            let d = self.draft.borrow();
            let Some(d) = d.as_ref() else { return };
            let mut stores = self.stores.borrow_mut();
            for p in created {
                if d.hidden(p) {
                    continue;
                }
                let parent = parent_of(p);
                let Some((weak, mirror)) = stores.get_mut(parent) else {
                    continue;
                };
                let Some(store) = weak.upgrade() else {
                    continue;
                };
                let pos = mirror
                    .binary_search_by(|x| d.inv.order(x, p))
                    .unwrap_or_else(|e| e);
                mirror.insert(pos, p.clone());
                pending.push((store, pos as u32, p.clone()));
            }
        }
        if pending.is_empty() {
            return;
        }
        // Keep the view at the top while the listing fills in, unless the user scrolled.
        let adj = self.list.vadjustment();
        let at_top = adj.as_ref().is_some_and(|a| a.value() < 1.0);
        for (store, pos, p) in pending {
            store.insert(pos, &gtk::StringObject::new(&p));
        }
        if at_top {
            if let Some(a) = adj {
                a.set_value(0.0);
                let list = self.list.downgrade();
                gtk::glib::idle_add_local_once(move || {
                    if let Some(list) = list.upgrade() {
                        let _ =
                            list.activate_action("list.scroll-to-item", Some(&0u32.to_variant()));
                    }
                });
            }
        }
    }

    fn toggle(&self, path: &str) {
        {
            let mut cur = self.draft.borrow_mut();
            let Some(d) = cur.as_mut() else { return };
            let Some(node) = d.inv.node(path) else { return };
            if node.native_doc || d.left_out(path, node.is_dir) {
                return;
            }
            let is_dir = node.is_dir;
            d.sel.toggle(path, is_dir);
        }
        self.refresh_rows();
        self.refresh_summary();
    }

    fn refresh_rows(&self) {
        self.items.borrow_mut().retain(|w| w.upgrade().is_some());
        let items: Vec<gtk::ListItem> = self
            .items
            .borrow()
            .iter()
            .filter_map(|w| w.upgrade())
            .collect();
        for item in items {
            if item.item().is_some() {
                self.fill(&item);
            }
        }
    }

    fn fill(&self, item: &gtk::ListItem) {
        let Some(p) = parts(item) else { return };
        let Some((path, row)) = item.item().and_then(|o| item_path(&o)) else {
            return;
        };
        p.expander.set_list_row(row.as_ref());
        let d = self.draft.borrow();
        let Some(d) = d.as_ref() else { return };
        let Some(node) = d.inv.node(&path) else {
            return;
        };
        self.filling.set(true);
        p.name
            .set_label(if row.is_some() { &node.name } else { &path });
        let left_out = d.left_out(&path, node.is_dir);
        // Native Google files keep the checkbox slot so names line up, but there is
        // nothing to tick: they stay in Drive.
        p.check.set_opacity(if node.native_doc { 0.0 } else { 1.0 });
        p.check.set_sensitive(!node.native_doc);
        p.check.set_can_focus(!node.native_doc);
        p.check.set_sensitive(!left_out);
        match d.sel.check(&path, node.is_dir) {
            Check::On => {
                p.check.set_inconsistent(false);
                p.check.set_active(!left_out);
            }
            Check::Off => {
                p.check.set_inconsistent(false);
                p.check.set_active(false);
            }
            Check::Mixed => {
                p.check.set_active(false);
                p.check.set_inconsistent(true);
            }
        }
        self.filling.set(false);
        p.icon.set_icon_name(Some(if node.is_dir {
            "folder-symbolic"
        } else if node.native_doc {
            "x-office-document-symbolic"
        } else {
            "text-x-generic-symbolic"
        }));
        let tag = if node.native_doc {
            "Stays in Drive"
        } else if left_out {
            "Left out by a rule"
        } else if node.error.is_some() {
            "Couldn\u{2019}t read"
        } else {
            // Say which side has it only once both sides are fully listed.
            let known = |p: &Phase| matches!(p, Phase::Done | Phase::Missing);
            let listed = if node.is_dir {
                known(&d.inv.local_dirs) && known(&d.inv.remote_dirs)
            } else {
                known(&d.inv.local_files) && known(&d.inv.remote_files)
            };
            match (listed, node.local, node.remote) {
                (false, _, _) => "",
                (true, true, false) => "Only on this computer",
                (true, false, true) => "Only in Drive",
                _ => "",
            }
        };
        p.tag.set_label(tag);
        p.tag.set_tooltip_text(node.error.as_deref());
        let inv = &d.inv;
        let files_failed = matches!(inv.remote_files, Phase::Failed(_))
            || matches!(inv.local_files, Phase::Failed(_));
        let loading = !inv.files_finished();
        let (count, size) = if node.native_doc {
            (String::new(), String::new())
        } else if !node.is_dir {
            (String::new(), human_bytes(node.size as f64))
        } else if node.error.is_some() {
            (String::new(), String::new())
        } else if node.files > 0 {
            (count_text(node.files), human_bytes(node.bytes as f64))
        } else if loading {
            ("Counting\u{2026}".into(), String::new())
        } else if files_failed {
            ("Didn\u{2019}t load".into(), String::new())
        } else {
            ("Empty".into(), String::new())
        };
        let partial = node.is_dir && node.files > 0 && (loading || files_failed);
        p.count.set_label(&count);
        p.count.set_tooltip_text(if !partial {
            None
        } else if loading {
            Some("So far. Still counting.")
        } else {
            Some("Some names didn\u{2019}t load, so there may be more.")
        });
        p.size.set_label(&size);
        for l in [&p.count, &p.size] {
            if partial {
                l.add_css_class("inventory-partial");
            } else {
                l.remove_css_class("inventory-partial");
            }
        }
        let detail = match (count.is_empty(), size.is_empty()) {
            (false, false) => format!("{count}, {size}"),
            (false, true) => count.clone(),
            (true, false) => size.clone(),
            (true, true) => node.error.clone().unwrap_or_default(),
        };
        let detail = if partial && loading {
            format!("{detail} so far")
        } else {
            detail
        };
        let state = match d.sel.check(&path, node.is_dir) {
            Check::On if !left_out => "will sync",
            Check::Mixed => "partly syncs",
            _ => "won't sync",
        };
        item.set_accessible_label_compat(&format!("{}, {state}. {tag} {detail}", node.name));
    }

    fn apply_search(&self) {
        let q = self.search.text().to_string();
        if q.trim().is_empty() {
            if let Some(sel) = self.tree.borrow().as_ref() {
                self.list.set_model(Some(sel));
            }
            return;
        }
        let d = self.draft.borrow();
        let Some(d) = d.as_ref() else { return };
        let store = gtk::gio::ListStore::new::<gtk::StringObject>();
        for p in d.inv.search(&q, 500) {
            if !d.hidden(&p) {
                store.append(&gtk::StringObject::new(&p));
            }
        }
        self.list
            .set_model(Some(&gtk::SingleSelection::new(Some(store))));
    }

    fn refresh_status(&self) {
        let d = self.draft.borrow();
        let Some(d) = d.as_ref() else { return };
        let inv = &d.inv;
        let failure = inv.failure();
        self.error_box.set_visible(failure.is_some());
        if let Some(f) = &failure {
            self.error_label.set_label(f);
        }
        let dirs_loading = !inv.remote_dirs.finished() || !inv.local_dirs.finished();
        let files_loading = !inv.files_finished();
        let root = inv.node("");
        let (files, bytes) = root.map(|n| (n.files, n.bytes)).unwrap_or((0, 0));
        let mut text = if dirs_loading {
            "Listing folders on both sides\u{2026}".to_string()
        } else if files_loading {
            format!(
                "Loading file names in the background: {} so far. You can choose now.",
                files_text(files, bytes)
            )
        } else if failure.is_some() {
            format!(
                "Listed so far: {}. Some names are missing.",
                files_text(files, bytes)
            )
        } else {
            format!("{} in total.", files_text(files, bytes))
        };
        if inv.remote_dirs == Phase::Missing {
            text.push_str(
                " The Google Drive folder doesn\u{2019}t exist yet; the first sync creates it.",
            );
        }
        if inv.local_dirs == Phase::Missing {
            text.push_str(
                " The folder on this computer doesn\u{2019}t exist yet; the first sync creates it.",
            );
        }
        let busy = (dirs_loading || files_loading) && failure.is_none();
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
        self.status.set_label(&text);
        self.status
            .set_visible(!(failure.is_some() && inv.is_empty()));
        let ready = d.folders_ready();
        self.confirm.set_sensitive(ready);
        self.confirm.set_tooltip_text(Some(if ready {
            "Save this choice and prepare a preview. Nothing syncs until you confirm it."
        } else if failure.is_some() {
            "The folder list didn't load. Try again first."
        } else {
            "Wait for the folder list"
        }));
    }

    fn refresh_summary(&self) {
        let d = self.draft.borrow();
        let Some(d) = d.as_ref() else { return };
        let t = d.totals();
        let inv = &d.inv;
        let loading = !inv.files_finished();
        let esc = |x: String| gtk::glib::markup_escape_text(&x).to_string();
        let text = if t.files + t.excluded_files == 0 && loading {
            "Counting files\u{2026}".to_string()
        } else if t.files == 0 && t.excluded_files == 0 {
            "There are no files here yet.".to_string()
        } else {
            let mut parts = vec![format!(
                "<b>{}</b> selected, {}",
                esc(count_text(t.files)),
                esc(human_bytes(t.bytes as f64))
            )];
            parts.push(if t.excluded_files > 0 {
                format!(
                    "<b>{}</b> excluded, {}",
                    esc(count_text(t.excluded_files)),
                    esc(human_bytes(t.excluded_bytes as f64))
                )
            } else {
                "nothing excluded".to_string()
            });
            // Space needed here is known once Drive's names are in (or so far while
            // they load), and never when Drive's file list failed.
            if !matches!(inv.remote_files, Phase::Failed(_) | Phase::Waiting) {
                parts.push(if t.download_bytes > 0 {
                    format!(
                        "about <b>{}</b> to download to this computer",
                        esc(human_bytes(t.download_bytes as f64))
                    )
                } else if loading {
                    "nothing to download yet".to_string()
                } else {
                    "nothing to download".to_string()
                });
            }
            let mut line = parts.join(" \u{b7} ");
            if loading {
                line.push_str(" (so far)");
            }
            if t.native_docs > 0 {
                line.push_str(&format!(
                    ". {} Google Doc{} stay{} in Drive.",
                    group(t.native_docs),
                    if t.native_docs == 1 { "" } else { "s" },
                    if t.native_docs == 1 { "s" } else { "" }
                ));
            } else {
                line.push('.');
            }
            let mut c = line.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => line,
            }
        };
        self.summary.set_markup(&text);
        self.summed_at.set(Some(std::time::Instant::now()));
        let mut warn = Vec::new();
        if !d.exact {
            warn.push("Some existing rules can\u{2019}t be shown here exactly. Saving rewrites them to match this tree; use Advanced Rules to keep them as written.".to_string());
        }
        if !d.kept.is_empty() {
            warn.push(format!(
                "{} pattern rule{} such as \u{201c}{}\u{201d} still appl{}.",
                d.kept.len(),
                if d.kept.len() == 1 { "" } else { "s" },
                d.kept[0].glob(),
                if d.kept.len() == 1 { "ies" } else { "y" }
            ));
        }
        self.warn.set_label(&warn.join(" "));
        self.warn.set_visible(!warn.is_empty());
        self.confirm.set_label(if d.first {
            "Prepare Preview"
        } else {
            "Save and Prepare Preview"
        });
    }
}

trait AccessibleLabel {
    fn set_accessible_label_compat(&self, text: &str);
}

impl AccessibleLabel for gtk::ListItem {
    /// GTK 4.8 has no ListItem accessible label; label the row's child instead.
    fn set_accessible_label_compat(&self, text: &str) {
        if let Some(c) = self.child() {
            c.update_property(&[gtk::accessible::Property::Label(text)]);
        }
    }
}
