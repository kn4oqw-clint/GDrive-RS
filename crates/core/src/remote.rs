//! rclone remote operations: listing remotes, browsing folders, check files, the
//! Google Drive OAuth flow, and resolving a Drive folder's web URL.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::config::{AppConfig, Job};
use crate::rclone::{rclone_command, run_capture, spawn_streaming, ProcessHandle};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteInfo {
    pub name: String,
    pub kind: String,
}

/// Parse `rclone listremotes --long` ("gdrive:   drive").
pub fn parse_listremotes(out: &str) -> Vec<RemoteInfo> {
    out.lines()
        .filter_map(|l| {
            let (name, kind) = l.split_once(':')?;
            Some(RemoteInfo {
                name: name.trim().to_string(),
                kind: kind.trim().to_string(),
            })
        })
        .filter(|r| !r.name.is_empty())
        .collect()
}

pub fn list_remotes(cfg: &AppConfig) -> Result<Vec<RemoteInfo>> {
    let mut cmd = rclone_command(cfg);
    cmd.args(["listremotes", "--long"]);
    Ok(parse_listremotes(&run_capture(cmd)?))
}

/// One entry of a folder listing (local or remote).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Entry {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "IsDir")]
    pub is_dir: bool,
    #[serde(rename = "Size", default)]
    pub size: i64,
    #[serde(rename = "ID", default)]
    pub id: Option<String>,
}

pub fn parse_lsjson(json: &str) -> Result<Vec<Entry>> {
    let mut v: Vec<Entry> = serde_json::from_str(json).context("parsing rclone lsjson")?;
    sort_entries(&mut v);
    Ok(v)
}

fn sort_entries(v: &mut [Entry]) {
    v.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

fn join_remote(job: &Job, rel: &str) -> String {
    let base = job.remote_path.trim_matches('/');
    let rel = rel.trim_matches('/');
    let path = match (base.is_empty(), rel.is_empty()) {
        (true, _) => rel.to_string(),
        (false, true) => base.to_string(),
        (false, false) => format!("{base}/{rel}"),
    };
    format!("{}:{}", job.remote, path)
}

/// List one remote folder (relative to the job's remote path).
pub fn list_remote_dir(cfg: &AppConfig, job: &Job, rel: &str) -> Result<Vec<Entry>> {
    let mut cmd = rclone_command(cfg);
    cmd.args([
        "lsjson",
        "--max-depth",
        "1",
        "--no-mimetype",
        // Match what syncs: native Google Docs are skipped, so don't offer them here.
        "--drive-skip-gdocs",
        &join_remote(job, rel),
    ]);
    parse_lsjson(&run_capture(cmd)?)
}

/// List one local folder (relative to the job's local path).
pub fn list_local_dir(root: &Path, rel: &str) -> Result<Vec<Entry>> {
    let dir = root.join(rel.trim_matches('/'));
    let mut v = Vec::new();
    for e in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let e = e?;
        let ft = e.file_type()?;
        if ft.is_symlink() {
            continue; // bisync does not follow symlinks without --copy-links
        }
        v.push(Entry {
            name: e.file_name().to_string_lossy().into_owned(),
            is_dir: ft.is_dir(),
            size: if ft.is_file() {
                e.metadata().map(|m| m.len() as i64).unwrap_or(0)
            } else {
                0
            },
            id: None,
        });
    }
    sort_entries(&mut v);
    Ok(v)
}

/// Create the `--check-access` file on both sides (step 2 of a new job's setup).
/// Existing check files are left alone.
pub fn ensure_check_files(cfg: &AppConfig, job: &Job) -> Result<()> {
    let local = job.local_path.join(&job.check_filename);
    if !local.exists() {
        fs::write(
            &local,
            "This file lets rclone bisync verify that both sides of the sync are reachable.\nDo not delete it.\n",
        )
        .with_context(|| format!("creating {}", local.display()))?;
    }
    let mut mkdir = rclone_command(cfg);
    mkdir.args(["mkdir", &job.remote_spec()]);
    run_capture(mkdir).context("creating the remote folder")?;
    let remote_file = join_remote(job, &job.check_filename);
    let mut check = rclone_command(cfg);
    check.args(["lsf", &remote_file]);
    let exists = run_capture(check)
        .map(|o| !o.trim().is_empty())
        .unwrap_or(false);
    if !exists {
        let mut copy = rclone_command(cfg);
        copy.arg("copyto").arg(&local).arg(&remote_file);
        run_capture(copy).context("uploading the check file")?;
    }
    Ok(())
}

/// Web URL of the job's folder on Google Drive (`lsjson --stat` returns its ID).
pub fn drive_folder_url(cfg: &AppConfig, job: &Job) -> Result<String> {
    if job.remote_path.trim_matches('/').is_empty() {
        return Ok("https://drive.google.com/drive/my-drive".into());
    }
    let mut cmd = rclone_command(cfg);
    cmd.args(["lsjson", "--stat", "--no-mimetype", &job.remote_spec()]);
    let out = run_capture(cmd)?;
    let e: Entry = serde_json::from_str(&out).context("parsing lsjson --stat")?;
    match e.id {
        Some(id) if !id.is_empty() => Ok(format!("https://drive.google.com/drive/folders/{id}")),
        _ => bail!("the remote did not report a folder ID (is it a Google Drive remote?)"),
    }
}

/// Find the authorization link rclone prints while waiting for the browser.
pub fn find_auth_url(line: &str) -> Option<String> {
    let start = line.find("http://127.0.0.1:")?;
    let url: String = line[start..]
        .chars()
        .take_while(|c| !c.is_whitespace())
        .collect();
    url.contains("/auth").then_some(url)
}

/// Start `rclone config create <name> drive scope=drive`. rclone opens the browser,
/// waits on a loopback port for the OAuth redirect and stores the token in its own
/// config. Output lines (including the auth URL) go to `on_line`.
pub fn start_drive_authorization(
    cfg: &AppConfig,
    name: &str,
    on_line: impl Fn(String) + Send + Sync + 'static,
    on_exit: impl FnOnce(Option<i32>) + Send + 'static,
) -> Result<ProcessHandle> {
    validate_remote_name(name)?;
    let mut cmd = rclone_command(cfg);
    cmd.args([
        "config",
        "create",
        name,
        "drive",
        "scope=drive",
        "config_is_local=true",
    ]);
    spawn_streaming(cmd, on_line, on_exit)
}

/// Re-run OAuth for an existing remote (`rclone config reconnect <name>:`).
pub fn start_reauthorization(
    cfg: &AppConfig,
    name: &str,
    on_line: impl Fn(String) + Send + Sync + 'static,
    on_exit: impl FnOnce(Option<i32>) + Send + 'static,
) -> Result<ProcessHandle> {
    validate_remote_name(name)?;
    let mut cmd: Command = rclone_command(cfg);
    cmd.args(["config", "reconnect", &format!("{name}:"), "--auto-confirm"]);
    spawn_streaming(cmd, on_line, on_exit)
}

/// rclone's docs page on creating your own Google Drive client ID.
pub const OWN_CLIENT_ID_DOCS: &str = "https://rclone.org/drive/#making-your-own-client-id";

/// Whether each Drive remote has its own OAuth client ID. Remotes without one use
/// rclone's shared client ID, whose request quota is shared by every rclone user,
/// which makes Drive slower. Only each remote's type and whether client_id is set
/// are read from the dump; tokens and secrets are dropped at once and never logged.
pub fn parse_own_client_ids(dump_json: &str) -> Result<Vec<(String, bool)>> {
    let v: serde_json::Value =
        serde_json::from_str(dump_json).context("parsing rclone config dump")?;
    let mut out: Vec<(String, bool)> = v
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(_, r)| r.get("type").and_then(|t| t.as_str()) == Some("drive"))
                .map(|(name, r)| {
                    let own = r
                        .get("client_id")
                        .and_then(|c| c.as_str())
                        .is_some_and(|c| !c.trim().is_empty());
                    (name.clone(), own)
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    Ok(out)
}

/// Drive remotes and whether each uses its own client ID (rclone config dump).
pub fn own_client_ids(cfg: &AppConfig) -> Result<Vec<(String, bool)>> {
    let mut cmd = rclone_command(cfg);
    cmd.args(["config", "dump"]);
    parse_own_client_ids(&run_capture(cmd)?)
}

/// Check a client ID and secret before saving. Messages never repeat the secret.
pub fn validate_client_credentials(client_id: &str, client_secret: &str) -> Result<()> {
    let id = client_id.trim();
    if id.is_empty()
        || id.chars().any(char::is_whitespace)
        || !id.ends_with(".apps.googleusercontent.com")
    {
        bail!("The client ID should look like 1234-abc.apps.googleusercontent.com.");
    }
    let secret = client_secret.trim();
    if secret.is_empty() || secret.chars().any(char::is_whitespace) {
        bail!("Enter the client secret from the same Google Cloud credential.");
    }
    Ok(())
}

/// Store a remote's own client ID and secret with rclone config update, without
/// refreshing the token; the user reconnects afterwards so a token is issued for the
/// new client. Errors are cleaned so the secret never appears in them.
pub fn set_own_client_id(
    cfg: &AppConfig,
    name: &str,
    client_id: &str,
    client_secret: &str,
) -> Result<()> {
    validate_remote_name(name)?;
    validate_client_credentials(client_id, client_secret)?;
    let secret = client_secret.trim();
    let mut cmd = rclone_command(cfg);
    cmd.args([
        "config",
        "update",
        name,
        "client_id",
        client_id.trim(),
        "client_secret",
        secret,
        "config_refresh_token",
        "false",
        "--non-interactive",
    ]);
    match run_capture(cmd) {
        Ok(_) => Ok(()),
        Err(e) => bail!(
            "{}",
            format!("{e:#}").replace(secret, "\u{2022}\u{2022}\u{2022}")
        ),
    }
}

pub fn validate_remote_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ' ' | '+' | '@'))
        && !name.ends_with(' ');
    if !ok {
        bail!("Remote names may use letters, digits, '_', '-', '.', '+', '@' and spaces.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn listremotes_parsing() {
        let r = parse_listremotes("gdrive:      drive\nwork drive: drive\nb2:         b2\n");
        assert_eq!(r.len(), 3);
        assert_eq!(
            r[1],
            RemoteInfo {
                name: "work drive".into(),
                kind: "drive".into()
            }
        );
    }

    #[test]
    fn lsjson_sorts_dirs_first() {
        let v = parse_lsjson(r#"[{"Path":"b.txt","Name":"b.txt","Size":3,"IsDir":false},{"Path":"A","Name":"A","Size":-1,"IsDir":true,"ID":"x1"}]"#).unwrap();
        assert_eq!(v[0].name, "A");
        assert_eq!(v[0].id.as_deref(), Some("x1"));
        assert!(!v[1].is_dir);
    }

    #[test]
    fn remote_path_joining() {
        let mut j = Job {
            remote: "g".into(),
            remote_path: "/Sync/".into(),
            ..Job::default()
        };
        assert_eq!(join_remote(&j, ""), "g:Sync");
        assert_eq!(join_remote(&j, "/a/b/"), "g:Sync/a/b");
        j.remote_path.clear();
        assert_eq!(join_remote(&j, "a"), "g:a");
    }

    #[test]
    fn local_listing() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("Zdir")).unwrap();
        fs::write(tmp.path().join("a.txt"), "abc").unwrap();
        std::os::unix::fs::symlink("/etc", tmp.path().join("link")).unwrap();
        let v = list_local_dir(tmp.path(), "").unwrap();
        assert_eq!(
            v.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["Zdir", "a.txt"]
        );
        assert_eq!(v[1].size, 3);
        assert!(list_local_dir(&PathBuf::from("/nonexistent-xyz"), "").is_err());
    }

    #[test]
    fn auth_url_detection() {
        let l = "NOTICE: If your browser doesn't open automatically go to the following link: http://127.0.0.1:53682/auth?state=abc123";
        assert_eq!(
            find_auth_url(l).as_deref(),
            Some("http://127.0.0.1:53682/auth?state=abc123")
        );
        assert_eq!(
            find_auth_url("NOTICE: Log in and authorize rclone for access"),
            None
        );
    }

    #[test]
    fn own_client_id_detection_reads_only_type_and_id() {
        let dump = r#"{
            "gdrive": {"type": "drive", "scope": "drive", "token": "{\"access_token\":\"x\"}"},
            "work": {"type": "drive", "client_id": "1-a.apps.googleusercontent.com", "client_secret": "s"},
            "blank": {"type": "drive", "client_id": "  "},
            "local": {"type": "alias", "remote": "/tmp"}
        }"#;
        assert_eq!(
            parse_own_client_ids(dump).unwrap(),
            vec![
                ("blank".to_string(), false),
                ("gdrive".to_string(), false),
                ("work".to_string(), true)
            ]
        );
        assert!(parse_own_client_ids("not json").is_err());
    }

    #[test]
    fn client_credentials_are_checked_without_echoing_the_secret() {
        assert!(validate_client_credentials("1-a.apps.googleusercontent.com", "GOCSPX-x").is_ok());
        let e = validate_client_credentials("nope", "GOCSPX-x")
            .unwrap_err()
            .to_string();
        assert!(!e.contains("GOCSPX"));
        assert!(validate_client_credentials("1-a.apps.googleusercontent.com", " ").is_err());
        assert!(validate_client_credentials("1 a.apps.googleusercontent.com", "x").is_err());
    }

    #[test]
    fn remote_names() {
        assert!(validate_remote_name("gdrive").is_ok());
        assert!(validate_remote_name("my drive 2").is_ok());
        assert!(validate_remote_name("bad:name").is_err());
        assert!(validate_remote_name("-x").is_err());
        assert!(validate_remote_name("").is_err());
    }
}
