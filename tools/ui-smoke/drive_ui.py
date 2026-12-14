"""Click through the running app via AT-SPI and assert on what the widgets say.

Started by run.sh, which sets up a demo job and launches the app. Reads widget
text only (no screenshots), so it never captures other windows on the desktop.
Exits non-zero on the first failed expectation.
"""

import sys
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi  # noqa: E402

APP_NAMES = {"rclone-gdrive-manager", "rclone Google Drive Sync"}
# Only drive the app process run.sh started, never another instance.
APP_PID = int(sys.argv[1]) if len(sys.argv) > 1 else None


def fail(msg):
    print(f"FAIL: {msg}", flush=True)
    sys.exit(1)


def find_app(timeout=30):
    end = time.time() + timeout
    while time.time() < end:
        desktop = Atspi.get_desktop(0)
        for i in range(desktop.get_child_count()):
            app = desktop.get_child_at_index(i)
            if app and app.get_name() in APP_NAMES and (APP_PID is None or app.get_process_id() == APP_PID):
                return app
        time.sleep(0.5)
    fail("app did not appear on the accessibility bus (is GTK_A11Y=atspi set?)")


def walk(node, depth=0):
    if node is None or depth > 60:
        return
    yield node
    try:
        count = node.get_child_count()
    except Exception:
        return
    for i in range(count):
        try:
            yield from walk(node.get_child_at_index(i), depth + 1)
        except Exception:
            continue


def showing(node):
    try:
        return node.get_state_set().contains(Atspi.StateType.SHOWING)
    except Exception:
        return False


def texts(root):
    out = []
    for n in walk(root):
        try:
            if showing(n) and n.get_role_name() == "label":
                out.append(n.get_name() or "")
        except Exception:
            pass
    return out


def top_window(app):
    return app.get_child_at_index(app.get_child_count() - 1)


def window_titles(app):
    return [app.get_child_at_index(i).get_name() for i in range(app.get_child_count())]


def button(root, name, timeout=15):
    end = time.time() + timeout
    while time.time() < end:
        for n in walk(root):
            try:
                if showing(n) and n.get_role_name() == "button" and n.get_name() == name:
                    return n
            except Exception:
                continue
        time.sleep(0.3)
    fail(f"button {name!r} not found")


def click(node):
    node.get_action_iface().do_action(0)


def expect_text(root, needle, timeout=30):
    end = time.time() + timeout
    while time.time() < end:
        if any(needle in t for t in texts(root)):
            print(f"ok: sees {needle!r}", flush=True)
            return
        time.sleep(0.5)
    fail(f"text {needle!r} not shown; visible labels: {texts(root)[:40]}")


def expect_window(app, title, timeout=10):
    end = time.time() + timeout
    while time.time() < end:
        if title in window_titles(app):
            return
        time.sleep(0.3)
    fail(f"window {title!r} not open; windows: {window_titles(app)}")


app = find_app()
main = app.get_child_at_index(0)

# New job is blocked until the reviewed initial sync.
expect_text(main, "Initial sync not done yet")

# Review: dry-run resync plans uploads and the one download, and no deletion.
click(button(main, "Review and Re-baseline..."))
expect_window(app, "Re-baseline dry run: Demo Documents")
review = top_window(app)
expect_text(review, "Dry run finished", timeout=60)
labels = texts(review)
if any("deletion" in t for t in labels):
    fail(f"resync review must not plan deletions: {labels}")
expect_text(review, "1 download")
click(button(review, "Run Re-baseline"))

# The transient resync finishes and the job is up to date.
expect_text(main, "Up to date", timeout=60)
expect_text(main, "Re-baseline (resync)")

# Exclude the first folder, save, and the job blocks pending a re-baseline.
click(button(main, "Exclusions..."))
expect_window(app, "Exclusions: Demo Documents")
excl = top_window(app)
click(button(excl, "Exclude"))
expect_text(excl, "excluded by its own rule")
click(button(excl, "Save Rules"))
expect_window(app, "Re-baseline dry run: Demo Documents")
review = top_window(app)
expect_text(review, "Dry run finished", timeout=60)
click(button(review, "Cancel"))
expect_text(main, "Filters changed: re-baseline required")

# Log viewer parses the log.
click(button(main, "View Log"))
expect_window(app, "Log: Demo Documents")
expect_text(top_window(app), "0 errors")

print("UI smoke test passed", flush=True)
