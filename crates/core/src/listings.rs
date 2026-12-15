//! Keep bisync's prior listings when a job's backend flags change.
//!
//! rclone renames a remote to `name{xxxxx}` whenever backend options are set on the
//! command line, and bisync names its listing files after that name. Verified on
//! rclone 1.60.1: `--drive-skip-gdocs` makes `gdrive{YRXYK}`, adding
//! `--drive-stop-on-upload-limit` makes `gdrive{60gkx}`, and a local folder becomes
//! `local{xxxxx}:/path` once a `--local-*` flag is set. So changing a job's backend
//! flags (a new app version, a speed profile, the user's own flags, or a first sync
//! that adds `--drive-chunk-size`) made the next run find no prior listings and abort
//! with a critical error that needs a full re-sync.
//!
//! Before a run, [`adopt_newest`] works out the name the run will use and, when the
//! newest complete pair of listings for the same folders sits under another name,
//! copies it there. Listings are only written by a successful run, so the newest pair
//! is the job's real prior state. When the name cannot be predicted (a backend flag
//! this module does not know), nothing is touched and bisync behaves as before.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use base64::Engine;
use md5::{Digest, Md5};
use regex::Regex;

use crate::config::{AppConfig, Job};
use crate::paths::AppPaths;
use crate::rclone::{bisync_args, ArgOptions, RunKind};
use crate::remote;
use crate::state::FileLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptKind {
    Bool,
    Size,
}

/// Backend options the app can canonicalize the way rclone does. Anything else
/// makes the name unpredictable.
fn option_kind(backend: &str, name: &str) -> Option<OptKind> {
    match (backend, name) {
        ("drive", "skip_gdocs" | "stop_on_upload_limit") => Some(OptKind::Bool),
        ("drive", "chunk_size") => Some(OptKind::Size),
        ("local", "no_check_updated" | "case_sensitive") => Some(OptKind::Bool),
        _ => None,
    }
}

/// rclone's SizeSuffix text: plain numbers are KiB, `b` bytes, `k`/`m`/`g`/`t`/`p`
/// binary multiples (an optional `i` and `B` follow). Written back as rclone prints
/// it: `64M` is `64Mi`, `1536k` is `1.500Mi`.
fn canonical_size(text: &str) -> Option<String> {
    let t = text.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let value: f64 = num.parse().ok()?;
    let unit = unit.strip_suffix('B').unwrap_or(unit);
    let unit = unit.strip_suffix('i').unwrap_or(unit);
    let shift = match unit.to_ascii_lowercase().as_str() {
        "" | "k" => 10,
        "b" => 0,
        "m" => 20,
        "g" => 30,
        "t" => 40,
        "p" => 50,
        _ => return None,
    };
    let bytes = value * (1u64 << shift) as f64;
    if bytes < 0.0 || bytes.fract() != 0.0 {
        return None;
    }
    let bytes = bytes as u64;
    let (scaled, suffix) = match bytes {
        0 => return Some("0".into()),
        b if b < 1 << 10 => (b as f64, ""),
        b if b < 1 << 20 => (b as f64 / (1u64 << 10) as f64, "Ki"),
        b if b < 1 << 30 => (b as f64 / (1u64 << 20) as f64, "Mi"),
        b if b < 1 << 40 => (b as f64 / (1u64 << 30) as f64, "Gi"),
        b if b < 1 << 50 => (b as f64 / (1u64 << 40) as f64, "Ti"),
        b => (b as f64 / (1u64 << 50) as f64, "Pi"),
    };
    Some(if scaled.fract() == 0.0 {
        format!("{scaled:.0}{suffix}")
    } else {
        format!("{scaled:.3}{suffix}")
    })
}

/// The `backend` options set in `argv`, canonicalized (a later flag wins, as in
/// rclone). None when an option is not one rclone's text form is known for.
fn overrides(argv: &[String], backend: &str) -> Option<BTreeMap<String, String>> {
    let prefix = format!("--{backend}-");
    let mut out = BTreeMap::new();
    let mut it = argv.iter().peekable();
    while let Some(word) = it.next() {
        let Some(rest) = word.strip_prefix(&prefix) else {
            continue;
        };
        let (flag, inline) = match rest.split_once('=') {
            Some((f, v)) => (f, Some(v.to_string())),
            None => (rest, None),
        };
        let name = flag.replace('-', "_");
        let value = match option_kind(backend, &name)? {
            OptKind::Bool => match inline.as_deref() {
                None | Some("true") => "true".to_string(),
                Some("false") => "false".to_string(),
                Some(_) => return None,
            },
            OptKind::Size => {
                let v = match inline {
                    Some(v) => v,
                    None => it.next()?.clone(),
                };
                canonical_size(&v)?
            }
        };
        out.insert(name, value);
    }
    Some(out)
}

/// The `{xxxxx}` rclone appends to a remote whose options are overridden: the first
/// five characters of the URL-safe base64 MD5 of `key='value'` pairs, sorted and
/// joined with commas. Empty when nothing is overridden.
fn suffix(opts: &BTreeMap<String, String>) -> Option<String> {
    if opts.is_empty() {
        return Some(String::new());
    }
    if opts.values().any(|v| v.contains('\'')) {
        return None;
    }
    let text = opts
        .iter()
        .map(|(k, v)| format!("{k}='{v}'"))
        .collect::<Vec<_>>()
        .join(",");
    let digest = Md5::digest(text.as_bytes());
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    Some(format!("{{{}}}", &encoded[..5]))
}

/// bisync's CanonicalPath: trim slashes at both ends, then replace whitespace and
/// `\ / : ? *` with `_`.
fn canonical(path: &str) -> String {
    replace_chars(path.trim_matches(|c| c == '/' || c == '\\'))
}

fn replace_chars(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_whitespace() || matches!(c, '\\' | '/' | ':' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// The names one job's listings can have: the one a run with given suffixes uses,
/// and a matcher for every suffix variant of the same folders.
struct SessionNames {
    local: String,
    remote: String,
    root: String,
}

impl SessionNames {
    fn new(job: &Job) -> Self {
        SessionNames {
            local: job.local_path.to_string_lossy().into_owned(),
            remote: job.remote.clone(),
            root: job.remote_path.trim_matches('/').to_string(),
        }
    }

    /// bisync's SessionName for these suffixes (from rclone 1.60's FsPath: a plain
    /// local path, or `name:root` with a trailing slash).
    fn name(&self, local_sfx: &str, remote_sfx: &str) -> String {
        let p1 = if local_sfx.is_empty() {
            format!("{}/", self.local)
        } else {
            format!("local{local_sfx}:{}/", self.local)
        };
        let p2 = format!("{}{remote_sfx}:{}/", self.remote, self.root);
        format!("{}..{}", canonical(&p1), canonical(&p2))
    }

    /// Matches the session name for any suffixes, so listings written under older
    /// flags are found.
    fn matcher(&self) -> Regex {
        let sfx = r"(?:\{[A-Za-z0-9_-]{5}\})?";
        let plain = regex::escape(&canonical(&format!("{}/", self.local)));
        let tail = |s: String| replace_chars(s.trim_end_matches(['/', '\\']));
        let hashed = regex::escape(&tail(format!(":{}/", self.local)));
        let remote = regex::escape(&replace_chars(&self.remote));
        let root = regex::escape(&tail(format!(":{}/", self.root)));
        Regex::new(&format!(
            r"^(?:{plain}|local\{{[A-Za-z0-9_-]{{5}}\}}{hashed})\.\.{remote}{sfx}{root}$"
        ))
        .expect("listing name pattern")
    }
}

/// Where bisync keeps its listings: `--workdir`, else rclone's cache directory.
fn workdir(argv: &[String]) -> Option<PathBuf> {
    let flag = |name: &str| {
        let mut found = None;
        let mut it = argv.iter();
        while let Some(w) = it.next() {
            if let Some(v) = w.strip_prefix(&format!("{name}=")) {
                found = Some(PathBuf::from(v));
            } else if w == name {
                found = it.next().map(PathBuf::from);
            }
        }
        found
    };
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(w) = flag("--workdir").or_else(|| env("RCLONE_WORKDIR")) {
        return Some(w);
    }
    let cache = flag("--cache-dir")
        .or_else(|| env("RCLONE_CACHE_DIR"))
        .or_else(|| env("XDG_CACHE_HOME").map(|c| c.join("rclone")))
        .or_else(|| env("HOME").map(|h| h.join(".cache/rclone")))?;
    Some(cache.join("bisync"))
}

/// A pair of listings copied to the name the next run uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adopted {
    pub from: String,
    pub to: String,
}

fn listing(dir: &Path, base: &str, side: &str) -> PathBuf {
    dir.join(format!("{base}.{side}.lst"))
}

/// In `dir`, make `expected` hold the newest complete pair of listings among the
/// session names `matcher` accepts. A replaced pair is kept as `.lst-replaced`.
fn adopt_in(dir: &Path, expected: &str, matcher: &Regex) -> Result<Option<Adopted>> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(None);
    };
    let mtime = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut newest: Option<(SystemTime, String)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(base) = name.strip_suffix(".path1.lst") else {
            continue;
        };
        if base != expected && !matcher.is_match(base) {
            continue;
        }
        let (Some(t1), Some(t2)) = (
            mtime(&listing(dir, base, "path1")),
            mtime(&listing(dir, base, "path2")),
        ) else {
            continue;
        };
        let t = t1.max(t2);
        let better = match &newest {
            None => true,
            Some((nt, nb)) => t > *nt || (t == *nt && base == expected && nb != expected),
        };
        if better {
            newest = Some((t, base.to_string()));
        }
    }
    let Some((_, from)) = newest.filter(|(_, b)| b != expected) else {
        return Ok(None);
    };
    for side in ["path1", "path2"] {
        let src = listing(dir, &from, side);
        let dst = listing(dir, expected, side);
        if dst.exists() {
            let kept = dir.join(format!("{expected}.{side}.lst-replaced"));
            fs::rename(&dst, &kept).with_context(|| format!("keeping {}", dst.display()))?;
        }
        let tmp = dir.join(format!("{expected}.{side}.lst-adopting"));
        fs::copy(&src, &tmp).with_context(|| format!("copying {}", src.display()))?;
        fs::rename(&tmp, &dst).with_context(|| format!("writing {}", dst.display()))?;
    }
    Ok(Some(Adopted {
        from,
        to: expected.to_string(),
    }))
}

/// The session name a `kind` run of `job` will use, given the remote's backend type.
/// None when it cannot be predicted. Only Drive remotes are named after the remote
/// itself (an alias, for one, is named after the folder it points to; checked on
/// rclone 1.60.1).
fn expected_name(argv: &[String], job: &Job, remote_type: &str) -> Option<String> {
    if remote_type != "drive" {
        return None;
    }
    let local_sfx = suffix(&overrides(argv, "local")?)?;
    let remote_sfx = suffix(&overrides(argv, remote_type)?)?;
    Some(SessionNames::new(job).name(&local_sfx, &remote_sfx))
}

/// Before a run: copy the job's newest prior listings to the name this run will use,
/// so a change of backend flags does not look like lost listings to bisync. Does
/// nothing while another run of the job holds its lock, or when the name cannot be
/// predicted.
pub fn adopt_newest(
    cfg: &AppConfig,
    job: &Job,
    paths: &AppPaths,
    kind: RunKind,
) -> Result<Option<Adopted>> {
    let Some(_lock) = FileLock::try_exclusive(&paths.lock_file(&job.id))? else {
        return Ok(None);
    };
    let argv = bisync_args(cfg, job, paths, kind, &ArgOptions::default())?;
    let Some(dir) = workdir(&argv) else {
        return Ok(None);
    };
    let remotes = remote::list_remotes(cfg)?;
    let Some(info) = remotes.iter().find(|r| r.name == job.remote) else {
        return Ok(None);
    };
    let Some(expected) = expected_name(&argv, job, &info.kind) else {
        return Ok(None);
    };
    adopt_in(&dir, &expected, &SessionNames::new(job).matcher())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn sfx(argv: &str, backend: &str) -> Option<String> {
        suffix(&overrides(&words(argv), backend)?)
    }

    #[test]
    fn suffixes_match_rclone() {
        // Captured from rclone 1.60.1 (`rclone lsf remote: -vv` and real bisync runs).
        assert_eq!(sfx("--drive-skip-gdocs", "drive").unwrap(), "{YRXYK}");
        assert_eq!(
            sfx("--drive-skip-gdocs --drive-stop-on-upload-limit", "drive").unwrap(),
            "{60gkx}"
        );
        assert_eq!(
            sfx(
                "--drive-skip-gdocs --drive-stop-on-upload-limit=true",
                "drive"
            )
            .unwrap(),
            "{60gkx}"
        );
        for chunk in ["--drive-chunk-size=64M", "--drive-chunk-size 64M"] {
            assert_eq!(
                sfx(
                    &format!("--drive-skip-gdocs --drive-stop-on-upload-limit {chunk}"),
                    "drive"
                )
                .unwrap(),
                "{WOPkK}"
            );
        }
        // The default value still counts as overridden.
        assert_eq!(
            sfx(
                "--drive-skip-gdocs --drive-stop-on-upload-limit --drive-chunk-size=8M",
                "drive"
            )
            .unwrap(),
            "{AoO1-}"
        );
        // A later flag wins.
        assert_eq!(
            sfx(
                "--drive-skip-gdocs --drive-stop-on-upload-limit --drive-skip-gdocs=false",
                "drive"
            )
            .unwrap(),
            "{8DQiB}"
        );
        assert_eq!(sfx("--local-no-check-updated", "local").unwrap(), "{yKcAd}");
        assert_eq!(
            sfx("--local-no-check-updated --local-case-sensitive", "local").unwrap(),
            "{mcGts}"
        );
        // Flags of other backends do not rename this one.
        assert_eq!(sfx("--drive-skip-gdocs --fast-list", "local").unwrap(), "");
        // Unknown options make the name unpredictable.
        assert_eq!(
            sfx("--drive-skip-gdocs --drive-acknowledge-abuse", "drive"),
            None
        );
    }

    #[test]
    fn sizes_are_written_like_rclone() {
        for (input, out) in [
            ("64M", "64Mi"),
            ("64Mi", "64Mi"),
            ("8M", "8Mi"),
            ("1G", "1Gi"),
            ("512", "512Ki"),
            ("1536k", "1.500Mi"),
            ("100b", "100"),
        ] {
            assert_eq!(canonical_size(input).as_deref(), Some(out), "{input}");
        }
        assert_eq!(canonical_size("lots"), None);
    }

    fn job(local: &str, remote: &str, root: &str) -> Job {
        Job {
            local_path: local.into(),
            remote: remote.into(),
            remote_path: root.into(),
            ..Job::default()
        }
    }

    #[test]
    fn session_names_match_bisync() {
        // Listing names bisync 1.60.1 wrote for these jobs.
        let personal =
            SessionNames::new(&job("/home/cchance/gdrive-personal", "personalGDrive", ""));
        assert_eq!(
            personal.name("", "{YRXYK}"),
            "home_cchance_gdrive-personal..personalGDrive{YRXYK}_"
        );
        let spaced = SessionNames::new(&job("/home/cchance/wxdrive", "WxAlerts GDrive", ""));
        assert_eq!(
            spaced.name("", ""),
            "home_cchance_wxdrive..WxAlerts_GDrive_"
        );
        // A --local-* flag renames the local side too (captured: "local{mcGts}__tmp_..").
        let local = SessionNames::new(&job("/tmp/x/a", "gd", "/Work Docs/"));
        assert_eq!(
            local.name("{mcGts}", "{60gkx}"),
            "local{mcGts}__tmp_x_a..gd{60gkx}_Work_Docs"
        );
        assert_eq!(local.name("", ""), "tmp_x_a..gd_Work_Docs");

        let m = personal.matcher();
        assert!(m.is_match("home_cchance_gdrive-personal..personalGDrive{YRXYK}_"));
        assert!(m.is_match("home_cchance_gdrive-personal..personalGDrive_"));
        assert!(!m.is_match("home_cchance_gdrive-personal..otherDrive{YRXYK}_"));
        assert!(!m.is_match("home_cchance_gdrive..personalGDrive{YRXYK}_"));
        assert!(!m.is_match("home_cchance_gdrive-personal..personalGDrive{YRXYK}_sub"));
        let m = local.matcher();
        assert!(m.is_match("local{mcGts}__tmp_x_a..gd{60gkx}_Work_Docs"));
        assert!(m.is_match("tmp_x_a..gd_Work_Docs"));
        assert!(!m.is_match("tmp_x_a..gd_Work_Docs_Old"));
    }

    #[test]
    fn newest_listings_move_to_the_new_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let names = SessionNames::new(&job("/home/u/g", "gd", ""));
        let m = names.matcher();
        let old = names.name("", "{YRXYK}");
        let new = names.name("", "{60gkx}");
        let write = |base: &str, text: &str, age_secs: u64| {
            for side in ["path1", "path2"] {
                let p = listing(dir, base, side);
                fs::write(&p, format!("{text} {side}")).unwrap();
                let t = SystemTime::now() - std::time::Duration::from_secs(age_secs);
                fs::File::options()
                    .write(true)
                    .open(&p)
                    .unwrap()
                    .set_modified(t)
                    .unwrap();
            }
        };
        // Only the old name has listings: they are copied, the originals stay.
        write(&old, "last good", 60);
        fs::write(dir.join(format!("{old}.path1.lst-dry")), "dry").unwrap();
        let a = adopt_in(dir, &new, &m).unwrap().unwrap();
        assert_eq!(
            (a.from.as_str(), a.to.as_str()),
            (old.as_str(), new.as_str())
        );
        assert_eq!(
            fs::read_to_string(listing(dir, &new, "path2")).unwrap(),
            "last good path2"
        );
        assert!(listing(dir, &old, "path1").exists());
        // Nothing to do once the new name holds the newest pair.
        assert_eq!(adopt_in(dir, &new, &m).unwrap(), None);

        // Switching back: the old name is stale and gets the newer pair; the stale
        // one is kept aside.
        write(&old, "stale", 3600);
        write(&new, "newest", 10);
        let a = adopt_in(dir, &old, &m).unwrap().unwrap();
        assert_eq!(a.from, new);
        assert_eq!(
            fs::read_to_string(listing(dir, &old, "path1")).unwrap(),
            "newest path1"
        );
        assert_eq!(
            fs::read_to_string(dir.join(format!("{old}.path1.lst-replaced"))).unwrap(),
            "stale path1"
        );

        // Incomplete pairs and other jobs' listings are ignored.
        let other = SessionNames::new(&job("/home/u/other", "gd", "")).name("", "{60gkx}");
        write(&other, "other job", 0);
        fs::remove_file(listing(dir, &new, "path2")).unwrap();
        assert_eq!(adopt_in(dir, &old, &m).unwrap(), None);
    }

    #[test]
    fn only_drive_remotes_are_predicted() {
        let j = job("/home/u/g", "gd", "");
        let argv = words("bisync /home/u/g gd: --drive-skip-gdocs --drive-stop-on-upload-limit");
        assert_eq!(
            expected_name(&argv, &j, "drive").as_deref(),
            Some("home_u_g..gd{60gkx}_")
        );
        assert_eq!(expected_name(&argv, &j, "alias"), None);
    }

    #[test]
    fn workdir_follows_flags_then_cache_dir() {
        assert_eq!(
            workdir(&words("bisync a b --workdir=/w")),
            Some(PathBuf::from("/w"))
        );
        assert_eq!(
            workdir(&words("bisync a b --cache-dir /c")),
            Some(PathBuf::from("/c/bisync"))
        );
    }
}
