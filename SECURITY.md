# Security policy

## Reporting a vulnerability

Please report security problems privately through GitHub: open the repository's
**Security** tab and choose **Report a vulnerability**. Do not open a public issue.
You should get a response within a week.

## Scope and design notes

- The app runs entirely as the unprivileged user; it never asks for root.
- Google OAuth tokens stay in rclone's own configuration. The app stores only the
  remote name and never reads or copies tokens.
- Each running sync exposes rclone's remote-control API on `127.0.0.1` only, without
  `--rc-no-auth`, so rclone keeps its configuration endpoints locked. The app reads
  only `core/stats` and `core/transferred`. Other local users on the same machine
  can read those transfer statistics (file names being transferred); keep that in
  mind on shared multi-user systems, or turn live statistics off in Preferences.
- Config, state, filter files and logs are created with user-only permissions.

Issues of interest include anything that could make a sync delete or overwrite data
without the review steps described in README.md, expose tokens, or run commands
with values a different user controls.
