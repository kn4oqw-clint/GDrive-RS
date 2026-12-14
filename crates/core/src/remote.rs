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

/// The user's own Google OAuth client, required for every new Drive remote.
///
/// rclone's built-in client is shared by every rclone install, and Google rate-limits
/// it: new sign-ins fail ("Error 403: rate_limit_exceeded") and syncs hit the shared
/// per-minute query quota. A personal Desktop-app client from the Google Cloud
/// console avoids both. Like the token, it is stored only in rclone's configuration,
/// never in this app's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthClient {
    pub id: String,
    pub secret: String,
}

impl OAuthClient {
    pub fn from_fields(id: &str, secret: &str) -> Result<Self> {
        let (id, secret) = (id.trim(), secret.trim());
        match (id.is_empty(), secret.is_empty()) {
            (true, _) => bail!("Enter your Google OAuth client ID."),
            (false, true) => bail!("Enter your Google OAuth client secret."),
            (false, false) => {
                if !id.ends_with(".apps.googleusercontent.com") || id.contains(char::is_whitespace)
                {
                    bail!("The client ID should look like 1234-abc.apps.googleusercontent.com (copy it from the Google Cloud console).");
                }
                if secret.contains(char::is_whitespace) {
                    bail!("The client secret cannot contain spaces.");
                }
                Ok(Self {
                    id: id.into(),
                    secret: secret.into(),
                })
            }
        }
    }
}

/// Arguments for `rclone config create` of a Drive remote.
pub fn drive_create_args(name: &str, client: &OAuthClient) -> Vec<String> {
    vec![
        "config".into(),
        "create".into(),
        name.into(),
        "drive".into(),
        "scope=drive".into(),
        format!("client_id={}", client.id),
        format!("client_secret={}", client.secret),
        "config_is_local=true".into(),
    ]
}

/// Arguments that point an existing Drive remote at a new OAuth client.
/// `config_refresh_token=false` stops rclone from starting the browser flow here
/// (verified with rclone 1.60.1); the old token stays until `reconnect` replaces
/// it, and it no longer works with the new client.
pub fn set_client_args(name: &str, client: &OAuthClient) -> Vec<String> {
    vec![
        "config".into(),
        "update".into(),
        name.into(),
        format!("client_id={}", client.id),
        format!("client_secret={}", client.secret),
        "config_refresh_token=false".into(),
    ]
}

/// Store a new OAuth client on an existing remote. Follow with
/// `start_reauthorization` so the token is issued to that client.
pub fn set_oauth_client(cfg: &AppConfig, name: &str, client: &OAuthClient) -> Result<()> {
    validate_remote_name(name)?;
    let mut cmd = rclone_command(cfg);
    cmd.args(set_client_args(name, client));
    // The output echoes the section, secret included, so it is dropped.
    run_capture(cmd)
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!(redact_secrets(&format!("{e:#}"))))
}

/// Jobs that sync with `name`, by label. A remote in use cannot be deleted.
pub fn jobs_using_remote(cfg: &AppConfig, name: &str) -> Vec<String> {
    cfg.jobs
        .iter()
        .filter(|j| j.remote == name)
        .map(|j| j.display_label().to_string())
        .collect()
}

/// Remove a remote from rclone's configuration (its token and client go with it).
/// Never touches files in Drive. Refuses while a job uses the remote, and refuses
/// names rclone does not list, because `rclone config delete` exits 0 for those.
pub fn delete_remote(cfg: &AppConfig, name: &str) -> Result<()> {
    validate_remote_name(name)?;
    let users = jobs_using_remote(cfg, name);
    if !users.is_empty() {
        bail!(
            "Remote \"{name}\" is used by: {}. Delete or change those jobs first.",
            users.join(", ")
        );
    }
    if !list_remotes(cfg)?.iter().any(|r| r.name == name) {
        bail!("rclone has no remote named \"{name}\".");
    }
    let mut cmd = rclone_command(cfg);
    cmd.args(["config", "delete", name]);
    run_capture(cmd).map(|_| ())
}

/// Mask credentials in a line of rclone config output. `config create` and
/// `reconnect` print the saved section, which includes the OAuth token and any
/// client secret; the dialog shows that output on screen.
pub fn redact_secrets(line: &str) -> String {
    let trimmed = line.trim_start();
    for key in ["token", "client_secret", "refresh_token", "access_token"] {
        if let Some(rest) = trimmed.strip_prefix(key) {
            if rest.trim_start().starts_with('=') {
                let indent = &line[..line.len() - trimmed.len()];
                return format!("{indent}{key} = (hidden)");
            }
        }
    }
    line.to_string()
}

/// Start `rclone config create <name> drive scope=drive`. rclone opens the browser,
/// waits on a loopback port for the OAuth redirect and stores the token in its own
/// config. Output lines (including the auth URL) go to `on_line`, with secrets masked.
pub fn start_drive_authorization(
    cfg: &AppConfig,
    name: &str,
    client: &OAuthClient,
    on_line: impl Fn(String) + Send + Sync + 'static,
    on_exit: impl FnOnce(Option<i32>) + Send + 'static,
) -> Result<ProcessHandle> {
    validate_remote_name(name)?;
    let mut cmd = rclone_command(cfg);
    cmd.args(drive_create_args(name, client));
    spawn_streaming(cmd, move |l| on_line(redact_secrets(&l)), on_exit)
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
    spawn_streaming(cmd, move |l| on_line(redact_secrets(&l)), on_exit)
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
    fn own_oauth_client() {
        assert!(OAuthClient::from_fields(" ", "").is_err());
        assert!(OAuthClient::from_fields("123-x.apps.googleusercontent.com", "").is_err());
        assert!(OAuthClient::from_fields("", "GOCSPX-abc").is_err());
        assert!(OAuthClient::from_fields("not-a-client-id", "GOCSPX-abc").is_err());
        let c =
            OAuthClient::from_fields(" 123-x.apps.googleusercontent.com ", "GOCSPX-abc\n").unwrap();
        assert_eq!(
            drive_create_args("work drive", &c),
            [
                "config",
                "create",
                "work drive",
                "drive",
                "scope=drive",
                "client_id=123-x.apps.googleusercontent.com",
                "client_secret=GOCSPX-abc",
                "config_is_local=true"
            ]
        );
    }

    #[test]
    fn changing_the_client_never_starts_oauth() {
        let c = OAuthClient::from_fields("9-z.apps.googleusercontent.com", "GOCSPX-q").unwrap();
        assert_eq!(
            set_client_args("WxAlerts GDrive", &c),
            [
                "config",
                "update",
                "WxAlerts GDrive",
                "client_id=9-z.apps.googleusercontent.com",
                "client_secret=GOCSPX-q",
                "config_refresh_token=false"
            ]
        );
    }

    #[test]
    fn remote_in_use_is_not_deleted() {
        let cfg = AppConfig {
            jobs: vec![Job {
                id: "w".into(),
                display_name: "WxAlerts".into(),
                remote: "WxAlerts GDrive".into(),
                ..Job::default()
            }],
            ..AppConfig::default()
        };
        assert_eq!(jobs_using_remote(&cfg, "WxAlerts GDrive"), ["WxAlerts"]);
        assert!(jobs_using_remote(&cfg, "other").is_empty());
        let err = delete_remote(&cfg, "WxAlerts GDrive")
            .unwrap_err()
            .to_string();
        assert!(err.contains("used by: WxAlerts"), "{err}");
    }

    #[test]
    fn secrets_are_masked_in_output() {
        // Shape of the section `rclone config create` prints (rclone 1.60.1).
        assert_eq!(
            redact_secrets("client_secret = SECRETVALUE"),
            "client_secret = (hidden)"
        );
        assert_eq!(
            redact_secrets(r#"token = {"access_token":"ya29.x","refresh_token":"1//y"}"#),
            "token = (hidden)"
        );
        assert_eq!(redact_secrets("type = drive"), "type = drive");
        assert_eq!(redact_secrets("[gdrive]"), "[gdrive]");
        assert_eq!(redact_secrets("tokenizer = x"), "tokenizer = x");
        assert_eq!(
            redact_secrets("NOTICE: Log in and authorize rclone for access"),
            "NOTICE: Log in and authorize rclone for access"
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
    fn remote_names() {
        assert!(validate_remote_name("gdrive").is_ok());
        assert!(validate_remote_name("my drive 2").is_ok());
        assert!(validate_remote_name("bad:name").is_err());
        assert!(validate_remote_name("-x").is_err());
        assert!(validate_remote_name("").is_err());
    }
}
