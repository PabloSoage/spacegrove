"""Drives the window for check_pkexec.sh: finds things by accessibility, clicks with the mouse."""
import subprocess
import sys
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi

out = sys.argv[1]
password = open("password").read()


def run(*a):
    return subprocess.run(a, capture_output=True, text=True).stdout.strip()


def shot(name):
    run("import", "-window", "root", f"{out}/{name}.png")


def nodes(n, depth=0):
    if n is None or depth > 40:
        return
    yield n
    for i in range(min(n.get_child_count(), 500)):
        try:
            yield from nodes(n.get_child_at_index(i), depth + 1)
        except Exception:
            pass


def window():
    d = Atspi.get_desktop(0)
    d.clear_cache()
    for i in range(d.get_child_count()):
        a = d.get_child_at_index(i)
        if a and "spacegrove" in (a.get_name() or "").lower():
            a.clear_cache()
            return a


def texts():
    w = window()
    r = []
    for n in nodes(w) if w else ():
        try:
            r.append((n.get_name() or "", n))
        except Exception:
            pass
    return r


def wait(what, test, seconds=25):
    end = time.time() + seconds
    while time.time() < end:
        try:
            r = test()
        except Exception as e:
            r = None
            print("  retry:", e)
        if r:
            print("ok:", what)
            return r
        time.sleep(0.4)
    shot("failed")
    print("FAILED:", what)
    d = Atspi.get_desktop(0)
    print("  programs:", [d.get_child_at_index(i).get_name() for i in range(d.get_child_count())])
    print("  window texts:", [t for t, _ in texts() if t][:80])
    print("  windows:", run("xdotool", "search", "--onlyvisible", "--name", "."))
    sys.exit(1)


def has(s):
    return next((n for t, n in texts() if s in t), None)


def dialog():
    for w in run("xdotool", "search", "--onlyvisible", "--name", "uthenticat").split():
        return w


def press():
    e = wait("the button is there", lambda: has("As administrator")).get_extents(Atspi.CoordType.SCREEN)
    run("xdotool", "mousemove", str(e.x + e.width // 2), str(e.y + e.height // 2), "click", "1")
    w = wait("the password dialog opens", dialog)
    time.sleep(1)
    return w


wait("the scan as a normal user", lambda: has("open"))
assert not has("hidden.bin")
shot("1-user")
w = press()
shot("2-dialog")
run("xdotool", "windowfocus", "--sync", w, "key", "Escape")
wait("cancelling closes the dialog", lambda: not dialog())
wait("it says that access was not given", lambda: has("access was not given"))
shot("3-cancelled")
wait("the window goes on after cancelling", lambda: has("open"))
w = press()
run("xdotool", "windowfocus", "--sync", w)
run("xdotool", "type", "--delay", "40", password)
run("xdotool", "key", "Return")
wait("the scan as administrator", lambda: has("(as administrator"))
time.sleep(1)
shot("4-administrator")
print("texts:", [t for t, _ in texts() if t][:60])
wait("the size of the folder only root can read", lambda: has("50.5 MB") or has("47.7 MB"))
