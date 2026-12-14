# UI smoke test

`run.sh` launches the real app against a throwaway demo job and clicks through the
main flows using the accessibility bus (AT-SPI): initial review and re-baseline,
excluding a folder, the filters-changed block, and the log viewer. It asserts on
the text the widgets show and exits non-zero on the first mismatch.

```sh
sudo apt install python3-gi gir1.2-atspi-2.0   # once
cargo build
tools/ui-smoke/run.sh
```

It runs in a private D-Bus session (`dbus-run-session`), so it never interacts with
a copy of the app you already have open, and only drives the process it started.
It needs a running desktop session. Units are installed under
`$XDG_RUNTIME_DIR/systemd/user` (read by systemd, wiped at logout) and removed when
the script exits; your real configuration is not touched. The app window appears
while the test runs; avoid clicking in it.
