//! Environment checks and helpers: lingering, login autostart, desktop detection.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};

use crate::paths::AppPaths;
use crate::APP_ID;

pub fn current_user() -> String {
    std::env::var("USER").unwrap_or_else(|_| {
        let uid = unsafe { libc::getuid() };
        uid.to_string()
    })
}

/// Whether `loginctl enable-linger` is active, so user units run at boot without a login.
pub fn linger_enabled() -> Option<bool> {
    let out = Command::new("loginctl")
        .args(["show-user", &current_user(), "--property=Linger", "--value"])
        .output()
        .ok()?;
    match String::from_utf8_lossy(&out.stdout).trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Enable lingering for the current user. polkit allows this for your own account
/// in an active local session on Debian; otherwise the error explains the sudo command.
pub fn enable_linger() -> Result<()> {
    let out = Command::new("loginctl")
        .args(["enable-linger", &current_user()])
        .output()
        .context("running loginctl")?;
    if !out.status.success() {
        bail!(
            "{}\nRun this in a terminal instead: sudo loginctl enable-linger {}",
            String::from_utf8_lossy(&out.stderr).trim(),
            current_user()
        );
    }
    Ok(())
}

pub fn is_gnome() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.to_uppercase().contains("GNOME"))
        .unwrap_or(false)
}

/// Is a StatusNotifierItem host (tray) registered on the session bus?
pub fn tray_host_available() -> bool {
    Command::new("busctl")
        .args(["--user", "status", "org.kde.StatusNotifierWatcher"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn inotify_max_user_watches() -> Option<u64> {
    fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The mount containing `path`, from the local `/proc/self/mountinfo` file:
/// (mount point, filesystem type, source).
pub fn mount_of(path: &Path) -> Option<(String, String, String)> {
    let canonical = path.canonicalize().ok()?;
    let info = fs::read_to_string("/proc/self/mountinfo").ok()?;
    mount_of_in(&info, &canonical.to_string_lossy())
}

/// The innermost mount containing `path`, parsed from mountinfo text.
pub fn mount_of_in(mountinfo: &str, path: &str) -> Option<(String, String, String)> {
    // mountinfo escapes spaces, tabs and backslashes as octal.
    let unescape = |s: &str| {
        s.replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\134", "\\")
    };
    let mut best: Option<(String, String, String)> = None;
    for line in mountinfo.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mount_point) = pre.split(' ').nth(4).map(unescape) else {
            continue;
        };
        let mut post = post.split(' ');
        let (Some(fstype), Some(source)) = (post.next(), post.next()) else {
            continue;
        };
        let contains = mount_point == "/"
            || path == mount_point
            || path.starts_with(&format!("{}/", mount_point.trim_end_matches('/')));
        if contains && best.as_ref().is_none_or(|b| mount_point.len() >= b.0.len()) {
            best = Some((mount_point, fstype.to_string(), unescape(source)));
        }
    }
    best
}

/// Why `path` must not be a job's local folder, if it must not.
///
/// A folder inside an rclone mount (or any other FUSE filesystem) is not local
/// storage. Syncing a drive against a mount of itself writes every "download" back
/// to the drive and shows Google Docs as exported placeholder files, which bisync
/// then tries to upload over the originals. `fuseblk` (NTFS/exFAT disks) is real
/// local storage and is allowed.
pub fn unsafe_local_folder(path: &Path) -> Option<String> {
    let (mount_point, fstype, source) = mount_of(path)?;
    unsafe_reason(&path.display().to_string(), &mount_point, &fstype, &source)
}

fn unsafe_reason(path: &str, mount_point: &str, fstype: &str, source: &str) -> Option<String> {
    if fstype == "fuse.rclone" {
        Some(format!(
            "{path} is inside an rclone mount of \"{source}\" (mounted at {mount_point}). Syncing against a mounted cloud drive writes every download back to the drive and can overwrite files. Choose a folder on a local disk."
        ))
    } else if fstype.starts_with("fuse.") {
        Some(format!(
            "{path} is on a {fstype} filesystem mounted at {mount_point}, not on a local disk. Choose a folder on a local disk."
        ))
    } else {
        None
    }
}

fn autostart_file(paths: &AppPaths) -> std::path::PathBuf {
    paths.autostart_dir.join(format!("{APP_ID}.desktop"))
}

pub fn autostart_enabled(paths: &AppPaths) -> bool {
    autostart_file(paths).exists()
}

/// Write or remove `~/.config/autostart/<app id>.desktop`. The app starts hidden in
/// the tray at login, which is what keeps the file watcher running.
pub fn set_autostart(paths: &AppPaths, enabled: bool, exe: &Path) -> Result<()> {
    let file = autostart_file(paths);
    if !enabled {
        if file.exists() {
            fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
        }
        return Ok(());
    }
    fs::create_dir_all(&paths.autostart_dir)?;
    let exec = crate::units::quote_exec_arg(&exe.to_string_lossy()).replace("%%", "%");
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=rclone Google Drive Sync\nComment=Two-way Google Drive sync with rclone bisync\n\
Exec={exec} --hidden\nIcon={APP_ID}\nTerminal=false\nX-GNOME-Autostart-enabled=true\nX-KDE-autostart-after=panel\n"
    );
    fs::write(&file, content).with_context(|| format!("writing {}", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic mount table: root disk, home disk, an rclone mount, a USB disk
    /// (fuseblk) and another FUSE filesystem.
    const MOUNTINFO: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
40 22 0:35 / /home/u rw shared:2 - btrfs /dev/nvme0n1p3 rw
90 40 0:61 / /home/u/DriveMount rw,nosuid,nodev shared:50 - fuse.rclone My\\040Drive: rw,user_id=1000
91 40 0:62 / /home/u/usb\\040disk rw shared:51 - fuseblk /dev/sdb1 rw
92 40 0:63 / /home/u/virtual rw shared:52 - fuse.examplefs examplefs rw";

    #[test]
    fn finds_innermost_mount() {
        let m = mount_of_in(MOUNTINFO, "/home/u/DriveMount/Projects/a.docx").unwrap();
        assert_eq!(
            m,
            (
                "/home/u/DriveMount".into(),
                "fuse.rclone".into(),
                "My Drive:".into()
            )
        );
        assert_eq!(
            mount_of_in(MOUNTINFO, "/home/u/Documents").unwrap().1,
            "btrfs"
        );
        assert_eq!(
            mount_of_in(MOUNTINFO, "/home/u/DriveMount2").unwrap().1,
            "btrfs",
            "prefix must end at a path boundary"
        );
        assert_eq!(mount_of_in(MOUNTINFO, "/etc").unwrap().1, "ext4");
        assert_eq!(
            mount_of_in(MOUNTINFO, "/home/u/usb disk/x").unwrap().1,
            "fuseblk"
        );
    }

    #[test]
    fn refuses_fuse_but_not_local_disks() {
        let reason = |p: &str| {
            let (mp, fs, src) = mount_of_in(MOUNTINFO, p).unwrap();
            unsafe_reason(p, &mp, &fs, &src)
        };
        assert!(reason("/home/u/DriveMount/Projects")
            .unwrap()
            .contains("rclone mount of \"My Drive:\""));
        assert!(reason("/home/u/virtual/x")
            .unwrap()
            .contains("fuse.examplefs"));
        assert!(reason("/home/u/Documents").is_none());
        assert!(
            reason("/home/u/usb disk").is_none(),
            "fuseblk is a local disk"
        );
    }

    #[test]
    fn autostart_toggle() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_roots(&tmp.path().join("c"), &tmp.path().join("s"));
        assert!(!autostart_enabled(&paths));
        set_autostart(&paths, true, Path::new("/usr/bin/rclone-gdrive-manager")).unwrap();
        assert!(autostart_enabled(&paths));
        let text = fs::read_to_string(autostart_file(&paths)).unwrap();
        assert!(text.contains("Exec=/usr/bin/rclone-gdrive-manager --hidden"));
        set_autostart(&paths, false, Path::new("/x")).unwrap();
        assert!(!autostart_enabled(&paths));
    }
}
