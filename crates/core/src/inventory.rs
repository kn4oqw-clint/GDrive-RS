//! Quick inventory for choosing what syncs, and turning that choice into filter rules.
//!
//! The folder tree comes first (rclone lsjson --dirs-only on Drive and a local walk),
//! then file names, sizes and counts fill in (rclone lsf). The user's selection is a
//! set of explicit overrides on top of a default; a parent's override covers every
//! descendant, loaded or not. The selection renders to the job's existing
//! File/Folder filter rules, ordered so rclone's first-match-wins gives the result the
//! tree shows, and is read back from them for the Exclusions editor.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::process::Command;

use serde::Deserialize;

use crate::config::{AppConfig, Job};
use crate::filters::{Action, FilterMatcher, FilterMode, FilterRule, RuleTarget};
use crate::rclone::rclone_command;

/// Which side of the sync a listing came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Local,
    Remote,
}

/// Progress of one listing (folders or files, on one side).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Waiting,
    Loading,
    Done,
    /// The root folder does not exist yet on this side. Not an error: it is created
    /// by the first sync.
    Missing,
    /// The listing failed. The tree must never show this as an empty folder.
    Failed(String),
}

impl Phase {
    pub fn finished(&self) -> bool {
        matches!(self, Phase::Done | Phase::Missing | Phase::Failed(_))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub is_dir: bool,
    pub local: bool,
    pub remote: bool,
    /// A native Google Doc, Sheet, Slides or similar file. Bisync skips these, so
    /// they stay in Drive and get no checkbox.
    pub native_doc: bool,
    /// A file's own size.
    pub size: u64,
    /// For a folder: files below it (recursive), each counted once across sides.
    pub files: u64,
    /// For a folder: bytes below it (recursive).
    pub bytes: u64,
    /// This folder could not be read on one side.
    pub error: Option<String>,
}

/// The inventory tree. Paths are relative to the sync root, "/"-separated, with no
/// leading slash; the root is "".
#[derive(Debug, Clone)]
pub struct Inventory {
    nodes: HashMap<String, Node>,
    children: HashMap<String, Vec<String>>,
    pub local_dirs: Phase,
    pub remote_dirs: Phase,
    pub local_files: Phase,
    pub remote_files: Phase,
}

impl Default for Inventory {
    fn default() -> Self {
        Self::new()
    }
}

pub fn parent_of(path: &str) -> &str {
    path.rfind('/').map(|i| &path[..i]).unwrap_or("")
}

fn name_of(path: &str) -> &str {
    path.rfind('/').map(|i| &path[i + 1..]).unwrap_or(path)
}

impl Inventory {
    pub fn new() -> Self {
        let mut nodes = HashMap::new();
        nodes.insert(
            String::new(),
            Node {
                is_dir: true,
                local: true,
                remote: true,
                ..Default::default()
            },
        );
        Self {
            nodes,
            children: HashMap::new(),
            local_dirs: Phase::Waiting,
            remote_dirs: Phase::Waiting,
            local_files: Phase::Waiting,
            remote_files: Phase::Waiting,
        }
    }

    pub fn node(&self, path: &str) -> Option<&Node> {
        self.nodes.get(path)
    }

    pub fn len(&self) -> usize {
        self.nodes.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn paths(&self) -> impl Iterator<Item = &String> {
        self.nodes.keys().filter(|p| !p.is_empty())
    }

    pub fn phase(&self, side: Side, files: bool) -> &Phase {
        match (side, files) {
            (Side::Local, false) => &self.local_dirs,
            (Side::Remote, false) => &self.remote_dirs,
            (Side::Local, true) => &self.local_files,
            (Side::Remote, true) => &self.remote_files,
        }
    }

    pub fn set_phase(&mut self, side: Side, files: bool, phase: Phase) {
        let slot = match (side, files) {
            (Side::Local, false) => &mut self.local_dirs,
            (Side::Remote, false) => &mut self.remote_dirs,
            (Side::Local, true) => &mut self.local_files,
            (Side::Remote, true) => &mut self.remote_files,
        };
        *slot = phase;
    }

    /// All file names have arrived from both sides (or a side failed or is missing).
    pub fn files_finished(&self) -> bool {
        self.local_files.finished() && self.remote_files.finished()
    }

    /// The first failure, as one plain sentence.
    pub fn failure(&self) -> Option<String> {
        for (side, phase) in [
            (Side::Remote, &self.remote_dirs),
            (Side::Local, &self.local_dirs),
            (Side::Remote, &self.remote_files),
            (Side::Local, &self.local_files),
        ] {
            if let Phase::Failed(m) = phase {
                let place = match side {
                    Side::Remote => "Google Drive",
                    Side::Local => "this computer",
                };
                return Some(format!("Couldn't list the folder on {place}. {m}"));
            }
        }
        None
    }

    fn mark(node: &mut Node, side: Side) {
        match side {
            Side::Local => node.local = true,
            Side::Remote => node.remote = true,
        }
    }

    /// Add a folder (and any missing parents). Returns the paths that are new.
    pub fn add_dir(&mut self, side: Side, path: &str) -> Vec<String> {
        let path = path.trim_matches('/');
        let mut created = Vec::new();
        if path.is_empty() {
            return created;
        }
        let mut cur = String::new();
        for part in path.split('/') {
            let parent = cur.clone();
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(part);
            match self.nodes.get_mut(&cur) {
                Some(n) => {
                    // A file and a folder with the same path cannot both exist on one
                    // side; treat the folder as authoritative.
                    n.is_dir = true;
                    Self::mark(n, side);
                }
                None => {
                    let mut n = Node {
                        name: part.to_string(),
                        is_dir: true,
                        ..Default::default()
                    };
                    Self::mark(&mut n, side);
                    self.nodes.insert(cur.clone(), n);
                    self.children.entry(parent).or_default().push(cur.clone());
                    created.push(cur.clone());
                }
            }
        }
        created
    }

    /// Add a file. Returns the paths that are new (missing parent folders first).
    /// Counts and sizes on every ancestor update once per file, whichever side sees
    /// it first; a larger size from the other side replaces the smaller one.
    pub fn add_file(&mut self, side: Side, path: &str, size: u64, native_doc: bool) -> Vec<String> {
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Vec::new();
        }
        let parent = parent_of(path).to_string();
        let mut created = self.add_dir(side, &parent);
        let (new_file, delta) = match self.nodes.get_mut(path) {
            Some(n) if !n.is_dir => {
                Self::mark(n, side);
                n.native_doc |= native_doc;
                let delta = size.saturating_sub(n.size);
                n.size = n.size.max(size);
                (false, delta)
            }
            Some(_) => return created,
            None => {
                let mut n = Node {
                    name: name_of(path).to_string(),
                    is_dir: false,
                    native_doc,
                    size,
                    ..Default::default()
                };
                Self::mark(&mut n, side);
                self.nodes.insert(path.to_string(), n);
                self.children
                    .entry(parent.clone())
                    .or_default()
                    .push(path.to_string());
                created.push(path.to_string());
                (true, size)
            }
        };
        let mut cur = parent.as_str();
        loop {
            if let Some(n) = self.nodes.get_mut(cur) {
                if new_file {
                    n.files += 1;
                }
                n.bytes += delta;
            }
            if cur.is_empty() {
                break;
            }
            cur = parent_of(cur);
        }
        created
    }

    pub fn set_error(&mut self, path: &str, message: &str) {
        if let Some(n) = self.nodes.get_mut(path.trim_matches('/')) {
            n.error = Some(message.to_string());
        }
    }

    /// Children of a folder: folders first, then files, by name ignoring case.
    pub fn children(&self, path: &str) -> Vec<String> {
        let mut v = self.children.get(path).cloned().unwrap_or_default();
        v.sort_by(|a, b| self.order(a, b));
        v
    }

    pub fn has_children(&self, path: &str) -> bool {
        self.children.get(path).is_some_and(|c| !c.is_empty())
    }

    /// Sort order of two siblings.
    pub fn order(&self, a: &str, b: &str) -> std::cmp::Ordering {
        let da = self.nodes.get(a).is_some_and(|n| n.is_dir);
        let db = self.nodes.get(b).is_some_and(|n| n.is_dir);
        db.cmp(&da).then_with(|| {
            name_of(a)
                .to_lowercase()
                .cmp(&name_of(b).to_lowercase())
                .then_with(|| a.cmp(b))
        })
    }

    /// Paths whose name contains the query (case-insensitive), folders first.
    pub fn search(&self, query: &str, limit: usize) -> Vec<String> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let mut v: Vec<String> = self
            .nodes
            .iter()
            .filter(|(p, n)| !p.is_empty() && n.name.to_lowercase().contains(&q))
            .map(|(p, _)| p.clone())
            .collect();
        v.sort_by(|a, b| self.order(a, b).then_with(|| a.cmp(b)));
        v.truncate(limit);
        v
    }
}

/// Totals for the current choice, over the files listed so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    /// Files that will sync, and their bytes.
    pub files: u64,
    pub bytes: u64,
    /// Files left out by an unticked box or a pattern rule, and their bytes.
    pub excluded_files: u64,
    pub excluded_bytes: u64,
    /// Selected files that are only in Drive: what the first sync downloads, so the
    /// extra space this computer needs.
    pub download_files: u64,
    pub download_bytes: u64,
    /// Native Google files, which stay in Drive and are not counted above.
    pub native_docs: u64,
}

impl Inventory {
    /// Add up what a selection syncs. left_out: a pattern rule excludes this path.
    /// hidden: a path the tree never shows (the access check file).
    pub fn totals(
        &self,
        sel: &Selection,
        left_out: impl Fn(&str, bool) -> bool,
        hidden: impl Fn(&str) -> bool,
    ) -> Totals {
        let mut t = Totals::default();
        for (path, n) in &self.nodes {
            if n.is_dir || path.is_empty() || hidden(path) {
                continue;
            }
            if n.native_doc {
                t.native_docs += 1;
                continue;
            }
            if sel.included(path) && !left_out(path, false) {
                t.files += 1;
                t.bytes += n.size;
                if n.remote && !n.local {
                    t.download_files += 1;
                    t.download_bytes += n.size;
                }
            } else {
                t.excluded_files += 1;
                t.excluded_bytes += n.size;
            }
        }
        t
    }
}

/// Check-box state of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    On,
    Off,
    /// Some of what is below differs from the folder itself.
    Mixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pick {
    pub include: bool,
    pub is_dir: bool,
}

/// What syncs: a default plus explicit overrides. Kept normalized: an override exists
/// only where it differs from what its parent implies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub default_include: bool,
    overrides: BTreeMap<String, Pick>,
}

impl Selection {
    pub fn new(default_include: bool) -> Self {
        Self {
            default_include,
            overrides: BTreeMap::new(),
        }
    }

    pub fn overrides(&self) -> impl Iterator<Item = (&String, &Pick)> {
        self.overrides.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.overrides.is_empty()
    }

    /// Whether this path syncs: the nearest override at or above it, else the default.
    pub fn included(&self, path: &str) -> bool {
        let mut cur = path.trim_matches('/');
        loop {
            if cur.is_empty() {
                return self.default_include;
            }
            if let Some(p) = self.overrides.get(cur) {
                return p.include;
            }
            cur = parent_of(cur);
        }
    }

    fn descendants<'a>(&'a self, path: &str) -> impl Iterator<Item = (&'a String, &'a Pick)> {
        let prefix = format!("{path}/");
        self.overrides
            .range(prefix.clone()..)
            .take_while(move |(k, _)| k.starts_with(&prefix))
    }

    pub fn check(&self, path: &str, is_dir: bool) -> Check {
        let on = self.included(path);
        if is_dir && self.descendants(path).any(|(_, p)| p.include != on) {
            return Check::Mixed;
        }
        if on {
            Check::On
        } else {
            Check::Off
        }
    }

    /// Include or exclude a path and everything below it, including what has not
    /// loaded yet. Earlier choices below it are replaced.
    pub fn set(&mut self, path: &str, is_dir: bool, include: bool) {
        let path = path.trim_matches('/').to_string();
        if path.is_empty() {
            self.overrides.clear();
            self.default_include = include;
            return;
        }
        let below: Vec<String> = self.descendants(&path).map(|(k, _)| k.clone()).collect();
        for k in below {
            self.overrides.remove(&k);
        }
        self.overrides.remove(&path);
        if self.included(parent_of(&path)) != include {
            self.overrides.insert(path, Pick { include, is_dir });
        }
    }

    /// Space or a click: an unchecked or mixed row becomes checked, a checked row
    /// unchecked. Returns the new value.
    pub fn toggle(&mut self, path: &str, is_dir: bool) -> bool {
        let include = self.check(path, is_dir) != Check::On;
        self.set(path, is_dir, include);
        include
    }

    /// The filter rules for this selection, deepest first so a re-included child is
    /// matched before its excluded parent.
    pub fn to_rules(&self) -> Vec<FilterRule> {
        let mut v: Vec<(&String, &Pick)> = self.overrides.iter().collect();
        v.sort_by(|a, b| {
            let da = a.0.matches('/').count();
            let db = b.0.matches('/').count();
            db.cmp(&da).then_with(|| a.0.cmp(b.0))
        });
        v.into_iter()
            .map(|(p, pick)| match (pick.include, pick.is_dir) {
                (true, true) => FilterRule::include_folder(p),
                (true, false) => FilterRule::include_file(p),
                (false, true) => FilterRule::exclude_folder(p),
                (false, false) => FilterRule::exclude_file(p),
            })
            .collect()
    }

    /// The choices in plain words, for example "Photos/2019 won't sync".
    pub fn describe(&self) -> Vec<String> {
        self.overrides
            .iter()
            .map(|(p, pick)| {
                if pick.include {
                    format!("{p} will sync")
                } else {
                    format!("{p} won't sync")
                }
            })
            .collect()
    }
}

/// A job's rules read back into a tree selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    pub selection: Selection,
    /// Pattern rules the tree cannot show. They are kept, ahead of the tree's rules.
    pub kept: Vec<FilterRule>,
    /// Saving the selection reproduces the same behaviour. False when a rule is
    /// shadowed by an earlier one, repeats what its parent implies, or a pattern rule
    /// comes after path rules (it would move ahead of them).
    pub exact: bool,
}

/// Read a job's rules into a selection plus the rules the tree cannot represent.
pub fn import_rules(mode: FilterMode, rules: &[FilterRule]) -> Imported {
    let mut selection = Selection::new(mode == FilterMode::Exclude);
    let mut kept = Vec::new();
    let mut taken: Vec<(String, bool)> = Vec::new();
    let mut raw: Vec<(String, Pick)> = Vec::new();
    let mut seen_path = false;
    let mut exact = true;
    for r in rules {
        let (path, is_dir) = match &r.target {
            RuleTarget::Pattern(_) => {
                if seen_path {
                    exact = false;
                }
                kept.push(r.clone());
                continue;
            }
            RuleTarget::File(p) => (p.clone(), false),
            RuleTarget::Folder(p) => (p.clone(), true),
        };
        seen_path = true;
        // First match wins: an earlier rule on the same path or an ancestor folder
        // makes this one unreachable.
        let shadowed = taken
            .iter()
            .any(|(q, qdir)| *q == path || (*qdir && path.starts_with(&format!("{q}/"))));
        if shadowed {
            exact = false;
            continue;
        }
        taken.push((path.clone(), is_dir));
        raw.push((
            path,
            Pick {
                include: r.action == Action::Include,
                is_dir,
            },
        ));
    }
    raw.sort_by_key(|(p, _)| p.matches('/').count());
    for (path, pick) in &raw {
        if selection.included(parent_of(path)) == pick.include {
            exact = false; // redundant: it repeats what the parent implies
        } else {
            selection.overrides.insert(path.clone(), *pick);
        }
    }
    Imported {
        selection,
        kept,
        exact,
    }
}

/// The job's new rule list: kept pattern rules first, then the tree's rules.
pub fn merge_rules(kept: &[FilterRule], selection: &Selection) -> Vec<FilterRule> {
    let mut v = kept.to_vec();
    v.extend(selection.to_rules());
    v
}

/// Planned paths that the selection leaves out (the access check file is always
/// allowed). Used to confirm a finished preview matches what the user ticked: an
/// empty result means it does.
pub fn outside_selection<'a>(
    sel: &Selection,
    check_filename: &str,
    paths: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    paths
        .into_iter()
        .map(|p| p.trim_matches('/'))
        .filter(|p| *p != check_filename && !sel.included(p))
        .map(str::to_string)
        .collect()
}

/// Paths where the generated rules would not do what the tree shows. Folders with
/// mixed contents, native Google files and paths hidden by kept pattern rules are
/// skipped. Empty means the rules match the selection.
pub fn mismatches(
    inv: &Inventory,
    selection: &Selection,
    mode: FilterMode,
    rules: &[FilterRule],
    kept: &[FilterRule],
    check_filename: &str,
) -> Vec<String> {
    let matcher = FilterMatcher::new(mode, rules, check_filename);
    let patterns = FilterMatcher::new(FilterMode::Exclude, kept, check_filename);
    let mut out: Vec<String> = inv
        .nodes
        .iter()
        .filter(|(p, n)| {
            !p.is_empty()
                && !n.native_doc
                && !patterns.is_excluded(p, n.is_dir)
                && selection.check(p, n.is_dir) != Check::Mixed
        })
        .filter(|(p, n)| matcher.is_excluded(p, n.is_dir) == selection.included(p))
        .map(|(p, _)| p.clone())
        .collect();
    out.sort();
    out
}

// Listing commands and parsers.

/// rclone lsjson output entry (only the fields the inventory needs).
#[derive(Debug, Deserialize)]
struct LsjsonEntry {
    #[serde(rename = "Path")]
    path: String,
    #[serde(rename = "IsDir", default)]
    is_dir: bool,
}

/// Folder paths from "rclone lsjson --dirs-only -R" output.
pub fn parse_lsjson_dirs(json: &str) -> Result<Vec<String>, String> {
    let v: Vec<LsjsonEntry> =
        serde_json::from_str(json).map_err(|e| format!("unexpected listing output: {e}"))?;
    Ok(v.into_iter().filter(|e| e.is_dir).map(|e| e.path).collect())
}

/// One entry of "rclone lsf --format psm --csv": path, size, MIME type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsfEntry {
    pub path: String,
    pub is_dir: bool,
    /// -1 when unknown (folders, and native Google files).
    pub size: i64,
    pub native_doc: bool,
}

/// Joins CSV lines into records: a quoted field may contain commas, quotes ("") and
/// newlines, so one record can span lines.
#[derive(Debug, Default)]
pub struct CsvRecords {
    pending: String,
}

impl CsvRecords {
    /// Feed one line (without its newline). Returns a record once it is complete.
    pub fn push_line(&mut self, line: &str) -> Option<Vec<String>> {
        if !self.pending.is_empty() {
            self.pending.push('\n');
        }
        self.pending.push_str(line);
        let mut fields = Vec::new();
        let mut cur = String::new();
        let mut quoted = false;
        let mut chars = self.pending.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '"' if quoted && chars.peek() == Some(&'"') => {
                    cur.push('"');
                    chars.next();
                }
                '"' => quoted = !quoted,
                ',' if !quoted => fields.push(std::mem::take(&mut cur)),
                c => cur.push(c),
            }
        }
        if quoted {
            return None; // the record continues on the next line
        }
        fields.push(cur);
        self.pending.clear();
        Some(fields)
    }
}

pub fn parse_lsf_fields(fields: &[String]) -> Option<LsfEntry> {
    let [path, size, mime] = fields else {
        return None;
    };
    if path.is_empty() {
        return None;
    }
    let is_dir = path.ends_with('/');
    let size = size.trim().parse::<i64>().unwrap_or(-1);
    Some(LsfEntry {
        path: path.trim_end_matches('/').to_string(),
        is_dir,
        size,
        native_doc: !is_dir && mime.starts_with("application/vnd.google-apps."),
    })
}

/// "rclone lsjson --dirs-only -R --fast-list" for the job's Drive folder.
pub fn remote_dirs_command(cfg: &AppConfig, job: &Job) -> Command {
    let mut cmd = rclone_command(cfg);
    cmd.args([
        "lsjson",
        "--dirs-only",
        "-R",
        "--fast-list",
        "--no-mimetype",
        "--no-modtime",
    ]);
    cmd.arg(job.remote_spec());
    cmd
}

/// "rclone lsf -R --fast-list --format psm --csv" for the job's Drive folder.
/// Native Google files are listed (not skipped) so the tree can show them.
pub fn remote_files_command(cfg: &AppConfig, job: &Job) -> Command {
    let mut cmd = rclone_command(cfg);
    cmd.args(["lsf", "-R", "--fast-list", "--format", "psm", "--csv"]);
    cmd.arg(job.remote_spec());
    cmd
}

/// Whether rclone's error output means the folder does not exist yet.
pub fn is_not_found(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    s.contains("directory not found") || s.contains("dir not found")
}

/// One plain sentence for a failed rclone listing (the raw text goes to the log).
pub fn listing_failure(stderr: &str) -> String {
    let s = stderr.to_lowercase();
    if s.contains("token") && (s.contains("expired") || s.contains("invalid_grant")) {
        "The Google account needs reconnecting.".into()
    } else if s.contains("no such host") || s.contains("dial tcp") || s.contains("network") {
        "Check the internet connection and try again.".into()
    } else if s.contains("didn't find section in config file") {
        "The Google account for this folder isn't set up.".into()
    } else {
        "Try again, or open View Log for details.".into()
    }
}

/// Walk a local folder. Calls dir for each folder and file for each regular file
/// (with its size) as it goes; folders it cannot read are reported through error
/// with their relative path. Symlinks are skipped, as bisync does not follow them.
/// Returns Err only when the root itself cannot be read.
pub fn walk_local(
    root: &Path,
    files: bool,
    stop: &dyn Fn() -> bool,
    dir: &mut dyn FnMut(&str),
    file: &mut dyn FnMut(&str, u64),
    error: &mut dyn FnMut(&str, String),
) -> Result<(), std::io::Error> {
    let mut stack = vec![String::new()];
    let mut first = true;
    while let Some(rel) = stack.pop() {
        if stop() {
            return Ok(());
        }
        let abs = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel)
        };
        let rd = match fs::read_dir(&abs) {
            Ok(rd) => rd,
            Err(e) if first => return Err(e),
            Err(e) => {
                error(&rel, e.to_string());
                continue;
            }
        };
        first = false;
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if ft.is_dir() {
                dir(&child);
                stack.push(child);
            } else if files && ft.is_file() {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                file(&child, size);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::{parse_rules_text, render_filter_file, rules_to_text};

    fn sample() -> Inventory {
        let mut inv = Inventory::new();
        for d in [
            "Documents",
            "Documents/Invoices",
            "Documents/Drafts",
            "Pictures",
            "Archive",
        ] {
            inv.add_dir(Side::Remote, d);
        }
        inv.add_dir(Side::Local, "Documents");
        inv.add_file(Side::Remote, "Documents/Invoices/a.pdf", 100, false);
        inv.add_file(Side::Local, "Documents/Invoices/a.pdf", 100, false);
        inv.add_file(Side::Remote, "Documents/Drafts/b.txt", 50, false);
        inv.add_file(Side::Remote, "Documents/Plan", 0, true);
        inv.add_file(Side::Local, "Pictures/c.jpg", 2000, false);
        inv
    }

    #[test]
    fn tree_counts_each_file_once_and_tracks_sides() {
        let inv = sample();
        let docs = inv.node("Documents").unwrap();
        assert!(docs.local && docs.remote);
        assert_eq!(docs.files, 3);
        assert_eq!(docs.bytes, 150);
        assert_eq!(inv.node("").unwrap().files, 4);
        assert!(inv.node("Documents/Plan").unwrap().native_doc);
        let pics = inv.node("Pictures").unwrap();
        assert!(pics.remote && pics.local);
        assert_eq!(
            inv.children("Documents"),
            vec!["Documents/Drafts", "Documents/Invoices", "Documents/Plan"]
        );
        assert_eq!(inv.search("inv", 10), vec!["Documents/Invoices"]);
    }

    #[test]
    fn totals_follow_the_selection() {
        let inv = sample();
        let mut sel = Selection::new(true);
        let none = |_: &str, _: bool| false;
        let shown = |_: &str| false;
        let t = inv.totals(&sel, none, shown);
        assert_eq!((t.files, t.bytes), (3, 2150));
        assert_eq!((t.excluded_files, t.excluded_bytes), (0, 0));
        // b.txt is only in Drive; a.pdf is on both sides; c.jpg only local.
        assert_eq!((t.download_files, t.download_bytes), (1, 50));
        assert_eq!(t.native_docs, 1);

        sel.set("Documents", true, false);
        sel.set("Documents/Invoices", true, true);
        let t = inv.totals(&sel, none, shown);
        assert_eq!((t.files, t.bytes), (2, 2100));
        assert_eq!((t.excluded_files, t.excluded_bytes), (1, 50));
        assert_eq!(t.download_bytes, 0);

        // A pattern rule and the hidden check file count as left out or not at all.
        let t = inv.totals(
            &sel,
            |p, _| p.ends_with(".jpg"),
            |p| p == "Documents/Invoices/a.pdf",
        );
        assert_eq!((t.files, t.bytes), (0, 0));
        assert_eq!((t.excluded_files, t.excluded_bytes), (2, 2050));
    }

    #[test]
    fn parent_toggle_covers_unloaded_descendants() {
        let mut s = Selection::new(true);
        s.set("Documents", true, false);
        // Nothing below Documents is loaded, yet all of it is excluded.
        assert!(!s.included("Documents/not/loaded/yet.txt"));
        s.set("Documents/Invoices", true, true);
        assert_eq!(s.check("Documents", true), Check::Mixed);
        assert_eq!(s.check("Documents/Invoices", true), Check::On);
        assert_eq!(s.check("Documents/Drafts", true), Check::Off);
        // Toggling a mixed parent includes the whole subtree and drops the exception.
        assert!(s.toggle("Documents", true));
        assert!(s.is_empty());
        assert_eq!(s.check("Documents", true), Check::On);
    }

    #[test]
    fn rules_for_nested_excludes() {
        let mut s = Selection::new(true);
        s.set("Archive", true, false);
        s.set("Pictures/2019", true, false);
        s.set("Pictures/2019/raw", true, false); // already covered: no extra rule
        s.set("Documents/secret.txt", false, false);
        assert_eq!(
            rules_to_text(&s.to_rules()),
            "- /Documents/secret.txt\n- /Pictures/2019/**\n- /Archive/**\n"
        );
        assert_eq!(
            s.describe(),
            vec![
                "Archive won't sync",
                "Documents/secret.txt won't sync",
                "Pictures/2019 won't sync"
            ]
        );
    }

    #[test]
    fn reincluded_child_comes_before_its_excluded_parent() {
        let mut s = Selection::new(true);
        s.set("Documents", true, false);
        s.set("Documents/Invoices", true, true);
        s.set("Documents/Invoices/old", true, false);
        let rules = s.to_rules();
        assert_eq!(
            rules_to_text(&rules),
            "- /Documents/Invoices/old/**\n+ /Documents/Invoices/**\n- /Documents/**\n"
        );
        let mut inv = sample();
        inv.add_file(Side::Remote, "Documents/Invoices/old/x.pdf", 1, false);
        inv.add_file(Side::Remote, "Documents/top.txt", 1, false);
        let m = mismatches(&inv, &s, FilterMode::Exclude, &rules, &[], "RCLONE_TEST");
        assert!(m.is_empty(), "rules disagree with the tree at {m:?}");
        let matcher = FilterMatcher::new(FilterMode::Exclude, &rules, "RCLONE_TEST");
        assert!(!matcher.is_excluded("Documents/Invoices/a.pdf", false));
        assert!(matcher.is_excluded("Documents/Invoices/old/x.pdf", false));
        assert!(matcher.is_excluded("Documents/Drafts/b.txt", false));
        assert!(matcher.is_excluded("Documents/top.txt", false));
    }

    #[test]
    fn special_characters_are_escaped() {
        let mut s = Selection::new(true);
        s.set("Photos [2019]/*best* {a,b}?", true, false);
        s.set("notes\\draft.txt", false, false);
        let rules = s.to_rules();
        let text = render_filter_file("j", FilterMode::Exclude, &rules, "RCLONE_TEST");
        assert!(text.contains("- /Photos \\[2019\\]/\\*best\\* \\{a,b\\}\\?/**\n"));
        assert!(text.contains("- /notes\\\\draft.txt\n"));
        let m = FilterMatcher::new(FilterMode::Exclude, &rules, "RCLONE_TEST");
        assert!(m.is_excluded("Photos [2019]/*best* {a,b}?/x.jpg", false));
        assert!(!m.is_excluded("Photos 2/xbestx ab1/x.jpg", false));
        assert!(m.is_excluded("notes\\draft.txt", false));
        // Escaped text parses back to the same literal paths.
        let back = parse_rules_text(&rules_to_text(&rules)).unwrap();
        assert_eq!(back, rules);
    }

    #[test]
    fn round_trip_keeps_existing_rules() {
        let existing = parse_rules_text(
            "- *.tmp\n- **/node_modules/**\n- /Documents/Drafts/**\n+ /Archive/keep.txt\n- /Archive/**\n",
        )
        .unwrap();
        let imp = import_rules(FilterMode::Exclude, &existing);
        assert!(imp.exact);
        assert_eq!(imp.kept.len(), 2);
        assert!(!imp.selection.included("Documents/Drafts/x"));
        assert!(imp.selection.included("Archive/keep.txt"));
        assert_eq!(imp.selection.check("Archive", true), Check::Mixed);
        // Saving without changes gives the same rules back (deepest first, which
        // only reorders rules that cannot affect each other).
        let merged = merge_rules(&imp.kept, &imp.selection);
        let mut a = merged.clone();
        let mut b = existing.clone();
        a.sort_by_key(|r| r.line());
        b.sort_by_key(|r| r.line());
        assert_eq!(a, b);
        assert_eq!(import_rules(FilterMode::Exclude, &merged), imp);
        // Untick one more folder: the patterns and earlier choices stay.
        let mut sel = imp.selection.clone();
        sel.set("Pictures/2019", true, false);
        let merged = merge_rules(&imp.kept, &sel);
        assert_eq!(
            rules_to_text(&merged),
            "- *.tmp\n- **/node_modules/**\n+ /Archive/keep.txt\n- /Documents/Drafts/**\n- /Pictures/2019/**\n- /Archive/**\n"
        );
        let again = import_rules(FilterMode::Exclude, &merged);
        assert!(again.exact);
        assert_eq!(again.selection, sel);
    }

    #[test]
    fn rules_that_cannot_round_trip_are_flagged() {
        // The include is unreachable: the folder rule above it matches first.
        let shadowed = parse_rules_text("- /Archive/**\n+ /Archive/keep.txt\n").unwrap();
        let imp = import_rules(FilterMode::Exclude, &shadowed);
        assert!(!imp.exact);
        assert!(!imp.selection.included("Archive/keep.txt"));
        // A pattern after path rules would move ahead of them.
        let late = parse_rules_text("- /Archive/**\n+ *.pdf\n").unwrap();
        assert!(!import_rules(FilterMode::Exclude, &late).exact);
        // Include mode: the default is excluded and + rules open folders.
        let inc = parse_rules_text("+ /Projects/**\n").unwrap();
        let imp = import_rules(FilterMode::Include, &inc);
        assert!(imp.exact);
        assert!(imp.selection.included("Projects/a.rs"));
        assert!(!imp.selection.included("Music/a.mp3"));
    }

    #[test]
    fn parses_lsjson_and_csv_lsf() {
        let dirs = parse_lsjson_dirs(
            r#"[{"Path":"A","Name":"A","IsDir":true},{"Path":"A/B","Name":"B","IsDir":true}]"#,
        )
        .unwrap();
        assert_eq!(dirs, vec!["A", "A/B"]);
        assert!(parse_lsjson_dirs("not json").is_err());
        let mut csv = CsvRecords::default();
        let lines = [
            "A/,-1,inode/directory",
            "\"A/x;y, [1].txt\",12,\"text/plain; charset=utf-8\"",
            "A/Plan,-1,application/vnd.google-apps.document",
            "\"A/two",
            "lines.txt\",3,text/plain",
        ];
        let got: Vec<LsfEntry> = lines
            .iter()
            .filter_map(|l| csv.push_line(l))
            .filter_map(|f| parse_lsf_fields(&f))
            .collect();
        assert_eq!(got.len(), 4);
        assert!(got[0].is_dir && got[0].path == "A");
        assert_eq!(got[1].path, "A/x;y, [1].txt");
        assert_eq!(got[1].size, 12);
        assert!(got[2].native_doc);
        assert_eq!(got[3].path, "A/two\nlines.txt");
    }

    #[test]
    fn local_walk_reports_folders_files_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/b")).unwrap();
        fs::write(dir.path().join("a/b/f.txt"), "hello").unwrap();
        let (mut dirs, mut files) = (Vec::new(), Vec::new());
        walk_local(
            dir.path(),
            true,
            &|| false,
            &mut |d| dirs.push(d.to_string()),
            &mut |f, s| files.push((f.to_string(), s)),
            &mut |_, _| {},
        )
        .unwrap();
        dirs.sort();
        assert_eq!(dirs, vec!["a", "a/b"]);
        assert_eq!(files, vec![("a/b/f.txt".to_string(), 5)]);
        let missing = walk_local(
            &dir.path().join("nope"),
            false,
            &|| false,
            &mut |_| {},
            &mut |_, _| {},
            &mut |_, _| {},
        );
        assert!(missing.is_err());
        assert!(is_not_found("ERROR : : error listing: directory not found"));
    }

    #[test]
    fn preview_plan_is_checked_against_the_selection() {
        let mut sel = Selection::new(true);
        sel.set("Documents", true, false);
        sel.set("Documents/Invoices", true, true);
        let plan = [
            "Documents/Invoices/a.pdf",
            "Documents/Drafts/b.txt",
            "Pictures/c.jpg",
            "RCLONE_TEST",
        ];
        assert_eq!(
            outside_selection(&sel, "RCLONE_TEST", plan),
            vec!["Documents/Drafts/b.txt".to_string()]
        );
        let mut only = Selection::new(false);
        only.set("Pictures", true, true);
        assert_eq!(
            outside_selection(&only, "RCLONE_TEST", ["Pictures/c.jpg", "RCLONE_TEST"]),
            Vec::<String>::new()
        );
    }
}
