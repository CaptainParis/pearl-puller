#!/usr/bin/env python3
"""dripleaf: the admin screen for Dripleaf pearl puller bots.

    sudo dripleaf

Shows every bot in /opt/dripleaf/bots: online or not, queue, chambers,
pearls and food, and the last pull. Single keys, shown at the bottom.
Python 3.8+, standard library only (curses), so it runs anywhere Python
does: a VPS over SSH, Termux on a phone, a tiny terminal.

Options (for testing, or bots outside /opt/dripleaf):
    --home DIR            look for bots in DIR/bots (default /opt/dripleaf)
    --bot NAME=CONFIG[:LOG]  also show the bot with this config (and log file)
"""

import argparse
import base64
import curses
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

POLL_S = 2.0
# the most read of one API answer, and of the end of a log file
MAX_ANSWER = 8 << 20
LOG_TAIL = 64 << 10
# `--user` (testing): user units instead of system ones
SYSTEMCTL = ["systemctl"]
JOURNAL = ["journalctl", "-u"]

MESSAGES = [
    ("saved", "pearl saved"),
    ("limit_reached", "you already have {limit} pearls saved, not this one"),
    ("on_my_way", "on my way, {left}"),
    ("queued", "queued #{place}, {left}"),
    ("pearls_none_left", "last pearl"),
    ("pearls_one_left", "1 pearl left"),
    ("pearls_left", "{count} pearls left"),
    ("labelled", "newest chamber named {label}"),
    ("no_chamber", "you own no pearl here"),
    ("forgot", "forgot chamber {label}"),
    ("unknown_chamber", "you have no pearl by that name"),
    ("not_online", "you must be online"),
    ("busy", "busy"),
    ("already_queued", "already queued"),
    ("queue_full", "queue full, try later"),
    ("pulled", "pulled"),
    ("pulled_public", ""),
    ("failed", "failed: {reason}"),
    ("reasons.owner_offline", "you went offline"),
    ("reasons.unreachable", "can't reach your chamber"),
    ("reasons.pearl_missing", "pearl gone"),
    ("reasons.disconnected", "I lost the connection, try again"),
    ("reasons.flipped", "trapdoor flipped, pearl didn't go"),
    ("reasons.no_change", "trapdoor didn't respond, ask an admin"),
    ("reasons.stuck", "server didn't answer in time"),
    ("reasons.combat", "stopped for a fight"),
    ("reasons.owner_left", "you left"),
    ("reasons.attached", "bot is being controlled"),
    ("reasons.expired", "you didn't rejoin in time"),
    ("reasons.cancelled", "cancelled"),
]


def span(d):
    """3h12m, 4m, 20s."""
    d = max(0, int(d))
    if d >= 3600:
        return "%dh%02dm" % (d // 3600, d % 3600 // 60)
    return "%dm" % (d // 60) if d >= 60 else "%ds" % d


def ago(t):
    if not t:
        return ""
    d = max(0, int(time.time() - t))
    for size, unit in ((86400, "d"), (3600, "h"), (60, "m")):
        if d >= size:
            return "%d%s ago" % (d // size, unit)
    return "%ds ago" % d


def load_json(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


# ------------------------------------------------------------------ bots


class Bot:
    def __init__(self, name, config, log=None, unit=None):
        self.name = name
        self.config = config
        self.folder = os.path.dirname(os.path.abspath(config))
        self.log = log
        self.unit = unit
        self.lock = threading.Lock()
        self.polling = threading.Lock()  # one poll at a time
        self.log_checked = 0.0
        self.service = None   # systemd ActiveState, or None without systemd
        self.status = None    # GET /status
        self.chambers = None  # GET /chambers
        self.api_error = ""
        self.limited = False  # logged in as a player, not the admin
        self.needs_login = False

    def cfg(self):
        return load_json(self.config) or {}

    def credentials(self):
        """The admin login, or else the first player login in the config."""
        api = self.cfg().get("api") or {}
        if not api.get("enabled"):
            return None, None, False
        if api.get("admin_password"):
            return api.get("bind", "127.0.0.1:8095"), ("admin", api["admin_password"]), False
        users = api.get("users") or {}
        for user, password in users.items():
            return api.get("bind", "127.0.0.1:8095"), (user, password), True
        return None, None, False

    def get(self, bind, login, path):
        token = base64.b64encode(("%s:%s" % login).encode()).decode()
        req = urllib.request.Request("http://%s%s" % (bind, path),
                                     headers={"Authorization": "Basic " + token})
        with urllib.request.urlopen(req, timeout=2) as r:
            return json.loads(r.read(MAX_ANSWER).decode())

    def post(self, bind, login, path, body):
        token = base64.b64encode(("%s:%s" % login).encode()).decode()
        req = urllib.request.Request("http://%s%s" % (bind, path), data=body.encode(),
                                     method="POST",
                                     headers={"Authorization": "Basic " + token,
                                              "Content-Type": "text/plain"})
        with urllib.request.urlopen(req, timeout=5) as r:
            return json.loads(r.read(MAX_ANSWER).decode())

    def unit_props(self):
        """MainPID, since when it runs, whether it starts at boot."""
        if not self.unit or not shutil.which("systemctl"):
            return {}
        try:
            out = subprocess.run(SYSTEMCTL + ["show", self.unit, "-p", "MainPID", "-p",
                                              "ActiveEnterTimestamp", "-p", "UnitFileState",
                                              "-p", "NRestarts"],
                                 stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                 universal_newlines=True, timeout=3).stdout
        except (OSError, subprocess.TimeoutExpired):
            return {}
        return dict(line.split("=", 1) for line in out.splitlines() if "=" in line)

    def poll(self):
        # skip if one is still running (slow systemctl or API): no pile-up
        if not self.polling.acquire(blocking=False):
            return
        try:
            self._poll()
        finally:
            self.polling.release()

    def _poll(self):
        service = None
        if self.unit and shutil.which("systemctl"):
            try:
                out = subprocess.run(SYSTEMCTL + ["show", self.unit, "-p", "ActiveState",
                                      "-p", "LoadState"], stdout=subprocess.PIPE,
                                     stderr=subprocess.DEVNULL, universal_newlines=True,
                                     timeout=3).stdout
                props = dict(line.split("=", 1) for line in out.splitlines() if "=" in line)
                if props.get("LoadState") == "loaded":
                    service = props.get("ActiveState")
            except (OSError, subprocess.TimeoutExpired):
                pass
        bind, login, limited = self.credentials()
        status = chambers = None
        error = ""
        if bind:
            try:
                status = self.get(bind, login, "/status")
                if not isinstance(status, dict):  # an old or broken program
                    status = None
                    raise ValueError
                # the admin status has the count; only a player login needs the list
                if limited:
                    chambers = self.get(bind, login, "/chambers")
            except urllib.error.HTTPError as e:
                error = {401: "API login refused", 403: "API login not whitelisted"}.get(
                    e.code, "API error %d" % e.code)
            except (urllib.error.URLError, OSError, ValueError):
                error = "no answer from its API"
        else:
            error = "API is off in its settings"
        # the journal is read at most every 15 s (it's the slow part)
        needs_login = False
        if service in ("active", "activating") and not (status or {}).get("connected"):
            needs_login = self.needs_login
            if time.time() - self.log_checked >= 15:
                self.log_checked = time.time()
                needs_login = "microsoft.com/link" in self.recent_log(40)
        with self.lock:
            self.service, self.status, self.chambers = service, status, chambers
            self.api_error, self.limited, self.needs_login = error, limited, needs_login

    def recent_log(self, lines):
        try:
            if self.unit and shutil.which("journalctl"):
                return subprocess.run(JOURNAL + [self.unit, "-n", str(lines),
                                       "--no-pager", "-o", "cat"], stdout=subprocess.PIPE,
                                      stderr=subprocess.DEVNULL, universal_newlines=True,
                                      timeout=3).stdout
            if self.log:
                # the end of the file only: a log can grow without bound
                with open(self.log, "rb") as f:
                    f.seek(max(0, f.seek(0, os.SEEK_END) - LOG_TAIL))
                    tail = f.read().decode(errors="replace")
                return "".join(tail.splitlines(True)[-lines:])
        except (OSError, subprocess.TimeoutExpired):
            pass
        return ""

    def view(self):
        """What the screen shows: (state word, color, fields, last line)."""
        with self.lock:
            s, svc = self.status or {}, self.service
            connected = s.get("connected")
            if svc in ("inactive", "deactivating"):
                state, color = "stopped", "dim"
            elif svc == "failed":
                state, color = "crashed", "red"
            elif svc == "activating":
                state, color = "starting", "yellow"
            elif self.needs_login:
                state, color = "sign-in", "red"
            elif connected and s.get("server_queue"):
                state, color = "in queue", "yellow"
            elif connected:
                state, color = "online", "green"
            elif self.status is not None:
                state, color = "joining", "yellow"
            elif svc == "active":
                state, color = "starting", "yellow"
            else:
                state, color = "offline", "red"
            if s.get("attached"):
                state, color = "attached", "magenta"
            queue = s.get("queue_len")
            if s.get("running"):
                queue = "%s+1" % queue if queue else "1"
            chambers = s.get("chambers")
            if chambers is None and isinstance(self.chambers, list):
                chambers = len(self.chambers)
            fields = {
                "queue": "-" if queue is None else str(queue),
                "chambers": "-" if chambers is None else str(chambers),
                "pearls": "-" if s.get("pearls") is None else str(s["pearls"]),
                "food": "-" if s.get("food") is None else str(s["food"]),
            }
            last = s.get("last_pull")
            if self.needs_login:
                line, lcolor = "needs a Microsoft sign-in: press m", "red"
            elif s.get("running"):
                line, lcolor = "pulling for %s now" % s["running"], "yellow"
            elif connected and s.get("server_queue"):
                q = s["server_queue"]
                eta = q.get("eta_s")
                line, lcolor = "server queue %s%s, waited %s" % (
                    q.get("position"), ", ETA %s" % span(eta) if eta else "",
                    span(q.get("queued_s") or 0)), "yellow"
            elif last:
                if last.get("result") == "pulled":
                    line, lcolor = "pulled %s %s" % (last.get("player"), ago(last.get("time"))), \
                        "green"
                else:
                    line, lcolor = "failed %s: %s %s" % (last.get("player"), last.get("reason"),
                                                         ago(last.get("time"))), "red"
            elif s.get("last_failure"):
                line, lcolor = "last failure: %s" % s["last_failure"], "red"
            elif self.status is None and svc not in ("inactive", "failed"):
                line, lcolor = self.api_error, "dim"
            elif self.status is not None:
                line, lcolor = "no pulls yet" + (" (limited view)" if self.limited else ""), \
                    "dim"
            else:
                line, lcolor = "", "dim"
            return state, color, fields, line, lcolor


def find_bots(home, extra):
    bots = []
    folder = os.path.join(home, "bots")
    try:
        names = sorted(os.listdir(folder))
    except OSError:
        names = []
    for name in names:
        cfg = os.path.join(folder, name, "config.json")
        if os.path.exists(cfg):
            bots.append(Bot(name, cfg, unit="dripleaf-%s.service" % name))
    for spec in extra:
        name, _, rest = spec.partition("=")
        cfg, _, log = rest.partition(":")
        bots.append(Bot(name, cfg, log=log or None))
    return bots


def needs_sudo(home, bots):
    """Not root, and there are bots we can't see: the bot folders are only
    for root and the bots' user, so their configs look missing."""
    if os.geteuid() == 0:
        return False
    if any(not os.access(b.config, os.R_OK) for b in bots):
        return True
    folder = os.path.join(home, "bots")
    if os.path.realpath(home) == "/opt/dripleaf" and os.path.isdir(folder):
        return True
    try:
        names = os.listdir(folder)
    except FileNotFoundError:
        return False
    except OSError:
        return True
    return any(os.path.isdir(os.path.join(folder, n)) and
               not os.access(os.path.join(folder, n), os.R_OK | os.X_OK) for n in names)


# ------------------------------------------------------------------ actions


def setup_program():
    here = os.path.dirname(os.path.realpath(__file__))
    path = os.path.join(here, "dripleaf_setup.py")
    return [sys.executable, path] if os.path.exists(path) else ["dripleaf-setup"]


def program(bot):
    for p in (os.path.join(os.path.dirname(bot.folder), os.pardir, "bin", "pearl_puller"),
              os.path.join(bot.folder, "pearl_puller")):
        if os.path.exists(p):
            return os.path.abspath(p)
    return shutil.which("pearl_puller")


def pause(text="Press Enter to go back."):
    try:
        input("\n" + text)
    except (EOFError, KeyboardInterrupt):
        pass


def run_outside(stdscr, fn):
    """Leave the screen, run fn in the normal terminal, come back."""
    curses.def_prog_mode()
    curses.endwin()
    old = signal.signal(signal.SIGINT, signal.SIG_IGN)
    try:
        fn()
    finally:
        signal.signal(signal.SIGINT, old)
        curses.reset_prog_mode()
        stdscr.clear()
        stdscr.refresh()


def show_log(bot):
    print("\033[1mLog: %s\033[0m  (Ctrl+C = back)\n" % bot.name)
    if bot.unit and shutil.which("journalctl"):
        cmd = JOURNAL + [bot.unit, "-n", "60", "-f", "--no-pager", "-o", "short"]
    elif bot.log:
        cmd = ["tail", "-n", "60", "-f", bot.log]
    else:
        print("No log found.")
        pause()
        return
    # Ctrl+C stops the log viewer only
    proc = subprocess.Popen(cmd, preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
    proc.wait()


def ask_yes(text):
    try:
        return input(text + " (y/n) ").strip().lower() in ("y", "yes")
    except (EOFError, KeyboardInterrupt):
        return False


def check(bot, path):
    exe = program(bot)
    if not exe:
        return True, ""
    r = subprocess.run([exe, path, "--check"], cwd=bot.folder, stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, universal_newlines=True)
    return r.returncode == 0, r.stdout.strip()


def save_config(bot, text):
    """Check a new config with the program, then put it in place."""
    fd, tmp = tempfile.mkstemp(dir=bot.folder, prefix=".config-", suffix=".json")
    with os.fdopen(fd, "w") as f:
        f.write(text)
    ok, why = check(bot, tmp)
    if not ok:
        os.unlink(tmp)
        return why
    st = os.stat(bot.config)
    os.chmod(tmp, st.st_mode & 0o777)
    try:
        os.chown(tmp, st.st_uid, st.st_gid)
    except OSError:
        pass
    os.replace(tmp, bot.config)
    return None


def edit_config(bot):
    editor = os.environ.get("VISUAL") or os.environ.get("EDITOR") or \
        next((e for e in ("nano", "vi") if shutil.which(e)), None)
    if not editor:
        print("No editor. Install nano: apt install nano")
        pause()
        return
    original = open(bot.config).read()
    text = original
    while True:
        fd, tmp = tempfile.mkstemp(prefix="dripleaf-%s-" % bot.name, suffix=".json")
        with os.fdopen(fd, "w") as f:
            f.write(text)
        os.chmod(tmp, 0o600)
        subprocess.run(editor.split() + [tmp])
        text = open(tmp).read()
        os.unlink(tmp)
        if text == original:
            print("No changes.")
            time.sleep(0.8)
            return
        error = save_config(bot, text)
        if not error:
            print("Saved.")
            restart_prompt(bot)
            return
        print("\n\033[31mInvalid config:\033[0m %s" % error)
        if not ask_yes("Fix it? (n = discard changes)"):
            return


def restart_prompt(bot):
    if bot.service is not None and \
            ask_yes("Restart %s to apply?" % bot.name):
        subprocess.run(SYSTEMCTL + ["restart", bot.unit])


def run_setup(args):
    subprocess.run(setup_program() + args)
    pause()


# ------------------------------------------------------------------ updates

# what the header says about updates; filled by check_updates()
UPDATE = {"ready": False, "auto": False, "what": "", "restart": []}
RELAUNCH = []  # set when this screen's own file was updated


def auto_update_on():
    state = load_json(os.path.join(ARGS.home, "state.json")) or {}
    return bool(state.get("auto_update"))


def check_updates():
    """Ask the setup program (in the background) whether anything is newer."""
    UPDATE["auto"] = auto_update_on()
    try:
        r = subprocess.run(setup_program() + ["--check-update"], stdout=subprocess.PIPE,
                           stderr=subprocess.DEVNULL, universal_newlines=True, timeout=90)
        info = json.loads(r.stdout.strip().splitlines()[-1])
    except (OSError, ValueError, IndexError, subprocess.TimeoutExpired):
        return
    what = []
    if info.get("tools"):
        what.append("dripleaf")
    if info.get("program"):
        what.append("program %s" % (info.get("newest") or "").replace("pearl-puller-", ""))
    UPDATE.update(ready=bool(what), what=" + ".join(what).strip(),
                  auto=bool(info.get("auto_update")),
                  restart=[str(n) for n in info.get("restart_pending") or []])


def update_menu(stdscr, say_now):
    """u: update now, or turn the daily automatic update on or off."""
    auto = auto_update_on()
    say_now("u: update now   a: turn auto-update %s   other key: back"
            % ("off" if auto else "on"))
    stdscr.timeout(-1)
    k = stdscr.getch()
    stdscr.timeout(500)
    me = os.path.realpath(__file__)
    try:
        before = os.stat(me).st_mtime
    except OSError:
        before = None
    if k in (ord("u"), ord("U")):
        run_outside(stdscr, lambda: run_setup(["--update"]))
        try:
            if before is not None and os.stat(me).st_mtime != before:
                RELAUNCH.append(True)  # this screen was updated: start the new one
        except OSError:
            pass
    elif k in (ord("a"), ord("A")):
        run_outside(stdscr, lambda: run_setup(["--auto-update", "off" if auto else "on"]))
    else:
        return
    threading.Thread(target=check_updates, daemon=True).start()


# ------------------------------------------------------------------ screen

COLORS = {}


def init_colors():
    if not curses.has_colors():
        for k in ("green", "red", "yellow", "cyan", "magenta", "dim", "title"):
            COLORS[k] = curses.A_BOLD if k in ("red", "title") else curses.A_NORMAL
        COLORS["dim"] = curses.A_DIM
        return
    curses.start_color()
    try:
        curses.use_default_colors()
        bg = -1
    except curses.error:
        bg = curses.COLOR_BLACK
    for i, (k, c) in enumerate((("green", curses.COLOR_GREEN), ("red", curses.COLOR_RED),
                                ("yellow", curses.COLOR_YELLOW), ("cyan", curses.COLOR_CYAN),
                                ("magenta", curses.COLOR_MAGENTA)), 1):
        curses.init_pair(i, c, bg)
        COLORS[k] = curses.color_pair(i)
    COLORS["dim"] = curses.A_DIM
    COLORS["title"] = COLORS["green"] | curses.A_BOLD


def put(win, y, x, text, attr=0):
    h, w = win.getmaxyx()
    if y < 0 or y >= h or x >= w:
        return
    text = text[:max(0, w - x - (1 if y == h - 1 else 0))]
    try:
        win.addstr(y, x, text, attr)
    except curses.error:
        pass


KEYS = [("⏎", "info"), ("c", "console"), ("s", "start"), ("x", "stop"), ("r", "restart"),
        ("l", "log"), ("e", "config"), ("t", "texts"), ("m", "login"), ("a", "add"),
        ("u", "update"), ("q", "quit")]


def footer(win, y, w, keys=None):
    x = 1
    for key, word in keys or KEYS:
        chunk = len(key) + len(word) + 3
        if x + chunk > w:
            y += 1
            x = 1
        put(win, y, x, key, COLORS["cyan"] | curses.A_BOLD)
        put(win, y, x + len(key) + 1, word, COLORS["dim"])
        x += chunk
    return y


def footer_rows(w, keys=None):
    rows, x = 1, 1
    for key, word in keys or KEYS:
        chunk = len(key) + len(word) + 3
        if x + chunk > w:
            rows, x = rows + 1, 1
        x += chunk
    return rows


def draw(win, bots, sel, message):
    win.erase()
    h, w = win.getmaxyx()
    if h < 7 or w < 30:
        put(win, 0, 0, "Make this window", COLORS["yellow"])
        put(win, 1, 0, "a bit bigger.", COLORS["yellow"])
        win.refresh()
        return
    put(win, 0, 1, "dripleaf", COLORS["title"])
    online = sum(1 for b in bots if b.view()[0] == "online")
    put(win, 0, 10, "%d/%d online" % (online, len(bots)), COLORS["dim"])
    if UPDATE["ready"]:
        note = "update: %s (u)" % UPDATE["what"] if w >= 60 else "u: new"
        put(win, 0, 23, note[:max(0, w - 34)], COLORS["yellow"] | curses.A_BOLD)
    elif UPDATE["restart"]:
        # bots still on the old program (left alone, mostly because they queued)
        note = "new program after restart (r): %s" % ", ".join(UPDATE["restart"]) \
            if w >= 60 else "r: new prog"
        put(win, 0, 23, note[:max(0, w - 34)], COLORS["yellow"])
    elif UPDATE["auto"] and w >= 48:
        put(win, 0, 23, "auto-update on", COLORS["dim"])
    clock = time.strftime("%H:%M:%S")
    put(win, 0, w - len(clock) - 1, clock, COLORS["dim"])
    put(win, 1, 0, "─" * w, COLORS["dim"])
    frows = footer_rows(w)
    body_end = h - frows - 2  # line above the footer separator
    wide = w >= 72
    y = 2
    if not bots:
        put(win, y, 1, "No bots. a = add.", COLORS["yellow"])
    if wide:
        put(win, y, 3, "%-14s %-9s %5s %5s %6s %5s  %s" % (
            "BOT", "STATE", "QUEUE", "CHMBR", "PEARLS", "FOOD", "LAST PULL"), COLORS["dim"])
        y += 1
    per = 1 if wide else 2
    visible = max(1, (body_end - y + 1) // per)
    top = min(max(0, sel - visible + 1), max(0, len(bots) - visible))
    for i in range(top, min(len(bots), top + visible)):
        b = bots[i]
        state, color, f, last, lcolor = b.view()
        mark = ">" if i == sel else " "
        hl = curses.A_BOLD if i == sel else 0
        put(win, y, 1, mark, COLORS["cyan"] | curses.A_BOLD)
        if wide:
            put(win, y, 3, "%-14s" % b.name[:14], hl)
            put(win, y, 18, "● " if state == "online" else "○ ", COLORS[color])
            put(win, y, 20, "%-7s" % state, COLORS[color] | hl)
            put(win, y, 28, "%5s %5s %6s %5s" % (f["queue"], f["chambers"], f["pearls"],
                                                 f["food"]), hl)
            put(win, y, 54, last, COLORS[lcolor])
            y += 1
        else:
            put(win, y, 3, b.name[:max(4, w - 30)], hl)
            x = 4 + min(len(b.name), max(4, w - 30))
            put(win, y, x, "● " if state == "online" else "○ ", COLORS[color])
            put(win, y, x + 2, state, COLORS[color] | hl)
            put(win, y + 1, 3, "q%s c%s p%s f%s " % (f["queue"], f["chambers"], f["pearls"],
                                                    f["food"]), COLORS["dim"])
            put(win, y + 1, 3 + len("q%s c%s p%s f%s " % (f["queue"], f["chambers"],
                                                         f["pearls"], f["food"])),
                last, COLORS[lcolor])
            y += 2
    if not wide and bots:
        legend = "q queue c chambers p pearls f food"
        if y <= body_end:
            put(win, body_end, 3, legend[:w - 4], COLORS["dim"])
    put(win, h - frows - 1, 0, "─" * w, COLORS["dim"])
    if message:
        put(win, h - frows - 1, 2, " %s " % message[:w - 6], COLORS["yellow"] | curses.A_BOLD)
    footer(win, h - frows, w)
    win.refresh()


def edit_texts(stdscr, bot):
    """Pick one of the bot's chat lines and type a new one."""
    cfg = load_json(bot.config)
    if not isinstance(cfg, dict):
        # never write a fresh {"chat": ...} over settings that only have a typo
        stdscr.erase()
        put(stdscr, 0, 1, "%s config unreadable (missing or typo)." % bot.name,
            COLORS["red"])
        put(stdscr, 1, 1, "Fix with e first. Any key.", COLORS["dim"])
        stdscr.refresh()
        stdscr.getch()
        return
    msgs = (cfg.get("chat") or {}).get("messages") or {}

    def current(key):
        if key.startswith("reasons."):
            return (msgs.get("reasons") or {}).get(key[8:])
        return msgs.get(key)

    sel = 0
    while True:
        stdscr.erase()
        h, w = stdscr.getmaxyx()
        put(stdscr, 0, 1, "What %s says" % bot.name, COLORS["title"])
        put(stdscr, 1, 1, "Enter: change   d: default   q: done", COLORS["dim"])
        visible = max(1, h - 4)
        top = min(max(0, sel - visible + 1), max(0, len(MESSAGES) - visible))
        for row, i in enumerate(range(top, min(len(MESSAGES), top + visible))):
            key, default = MESSAGES[i]
            value = current(key)
            shown = default if value is None else (value or "(off)")
            attr = curses.A_REVERSE if i == sel else 0
            put(stdscr, 3 + row, 1, "%-22s" % key[:22], attr | COLORS["cyan"])
            put(stdscr, 3 + row, 24, shown, attr | (COLORS["dim"] if value is None else 0))
        stdscr.refresh()
        k = stdscr.getch()
        if k in (ord("q"), 27):
            return
        if k in (curses.KEY_UP, ord("k")):
            sel = max(0, sel - 1)
        elif k in (curses.KEY_DOWN, ord("j")):
            sel = min(len(MESSAGES) - 1, sel + 1)
        elif k in (10, 13, curses.KEY_ENTER, ord("d")):
            key, default = MESSAGES[sel]
            if k == ord("d"):
                new = None
            else:
                # the label on its own line, typing on the last one: works at any width
                put(stdscr, h - 2, 0, " " * (w - 1))
                put(stdscr, h - 2, 1, "New text (Enter = keep, off = none):"[:w - 2],
                    COLORS["yellow"])
                put(stdscr, h - 1, 0, " " * (w - 1))
                curses.echo()
                curses.curs_set(1)
                try:
                    raw = stdscr.getstr(h - 1, 1, 200)
                except curses.error:
                    raw = b""
                finally:
                    curses.noecho()
                    curses.curs_set(0)
                new = raw.decode(errors="replace").strip()
                if not new:
                    continue
                if new.lower() == "off":
                    new = ""
            cfg = load_json(bot.config)
            if not isinstance(cfg, dict):
                return
            chat = cfg.setdefault("chat", {})
            m = chat.setdefault("messages", {})
            target, name = (m.setdefault("reasons", {}), key[8:]) \
                if key.startswith("reasons.") else (m, key)
            if new is None:
                target.pop(name, None)
            else:
                target[name] = new
            if not m.get("reasons"):
                m.pop("reasons", None)
            if not m:
                chat.pop("messages", None)
            error = save_config(bot, json.dumps(cfg, indent=2) + "\n")
            if error:
                put(stdscr, h - 1, 0, " " * (w - 1))
                put(stdscr, h - 1, 1, ("Not saved: " + error)[:w - 2], COLORS["red"])
                stdscr.getch()
            else:
                msgs = (cfg.get("chat") or {}).get("messages") or {}
                bot.texts_changed = True


def info_rows(bot, reveal):
    """(label, value, color) rows for the info screen."""
    cfg = bot.cfg()
    api = cfg.get("api") or {}
    att = cfg.get("attach") or {}
    st = bot.status or {}
    state = load_json(os.path.join(ARGS.home, "state.json")) or {}
    rec = (state.get("bots") or {}).get(bot.name) or {}
    u = bot.unit_props()
    q = st.get("server_queue") or {}
    word, color = bot.view()[:2]
    rows = [("state", word + ("  (pos %s, ETA %s)" % (q.get("position"), span(q["eta_s"])
                                                           if q.get("eta_s") else "?")
                             if q else ""), color)]
    if st.get("username"):
        rows.append(("player", "%s at %s" % (st["username"], " ".join(
            map(str, st.get("position") or [])) or "?"), None))
    rows += [
        ("account", "%s (%s)" % (cfg.get("account", "?"), cfg.get("auth", "offline")), None),
        ("server", str(cfg.get("server", "?")), None),
        ("api", "http://%s" % api.get("bind") if api.get("enabled") else "off", None),
        ("login", "admin / %s" % (api.get("admin_password") if reveal else
                                        "******** (p = show)")
         if api.get("admin_password") else "none", None),
        ("hub", "peer on %s" % api["peer_bind"] if api.get("peer_bind") else
         "off (sudo dripleaf-setup --hub)", None),
        ("attach", "%s  (%s)" % (att.get("bind"), ", ".join(att.get("allow") or []) or
                                 "nobody allowed") if att else "off", None),
        ("home", " ".join(map(str, cfg.get("home") or [])) or "its spot by the chambers at the first pull", None),
        ("players", "%d on the whitelist" % len(cfg.get("whitelist") or [])
         if cfg.get("whitelist") else "everyone", None),
        ("chat", "whisper only" if not (cfg.get("chat") or {}).get("public_commands")
         else "public commands on", None),
        ("webhooks", str(len(cfg.get("webhooks") or [])), None),
        ("chambers", "%s   pearls %s   food %s" % (st.get("chambers", "-"),
                                                   st.get("pearls", "-"), st.get("food", "-")),
         None),
        ("pulls", "%s done, %s failed" % (st.get("pulls_done", "-"), st.get("pulls_failed", "-")),
         None),
    ]
    if u:
        since = u.get("ActiveEnterTimestamp") or ""
        rows.append(("service", "%s  pid %s  %s  since %s  restarts %s" % (
            bot.unit, u.get("MainPID", "?"),
            "starts at boot" if u.get("UnitFileState") == "enabled" else "NOT at boot",
            since.split(" ", 1)[-1] if since else "-", u.get("NRestarts", "0")), None))
    rows += [
        ("program", str(state.get("program", "?")), None),
        ("folder", bot.folder, None),
        ("config", bot.config, None),
    ]
    if rec.get("from"):
        rows.append(("from", "ZenithProxy in %s" % rec["from"], None))
    if bot.api_error:
        rows.append(("problem", bot.api_error, "red"))
    return rows


INFO_KEYS = [("c", "console"), ("l", "log"), ("e", "config"), ("t", "texts"),
             ("r", "restart"), ("p", "password"), ("esc", "back")]


def bot_info(stdscr, bot):
    """Everything about one bot. Returns an action key for the main screen,
    or None."""
    reveal = False
    stdscr.timeout(1000)
    try:
        while True:
            stdscr.erase()
            h, w = stdscr.getmaxyx()
            put(stdscr, 0, 1, bot.name, COLORS["title"])
            put(stdscr, 0, len(bot.name) + 3, "info", COLORS["dim"])
            put(stdscr, 1, 0, "─" * w, COLORS["dim"])
            frows = footer_rows(w, INFO_KEYS)
            last = h - frows - 2  # last row for info
            col = 11
            y = 2
            for label, value, color in info_rows(bot, reveal):
                for n, part in enumerate(wrap(value, max(10, w - col - 1))):
                    if y > last:
                        break
                    if n == 0:
                        put(stdscr, y, 1, label, COLORS["dim"])
                    put(stdscr, y, col, part.strip() if n else part,
                        COLORS[color] if color else 0)
                    y += 1
            put(stdscr, h - frows - 1, 0, "─" * w, COLORS["dim"])
            footer(stdscr, h - frows, w, INFO_KEYS)
            stdscr.refresh()
            k = stdscr.getch()
            if k == -1:
                threading.Thread(target=bot.poll, daemon=True).start()
                continue
            ch = chr(k).lower() if 0 <= k < 256 else ""
            if k == 27 or ch in ("q", "i"):
                return None
            if ch == "p":
                reveal = not reveal
            elif ch in ("c", "l", "e", "t", "r"):
                return ch
    finally:
        stdscr.timeout(500)


def wrap(text, width):
    width = max(3, width)  # each piece moves on by at least one character
    out = []
    for line in text.splitlines() or [""]:
        while len(line) > width:
            out.append(line[:width])
            line = "  " + line[width:]
        out.append(line)
    return out


def console(stdscr, bot):
    """The bot's chat, live, and a line to say things as the bot."""
    bind, login, limited = bot.credentials()
    if not bind or limited:
        return "console needs api.admin_password"
    lines, last, typed, history, hpos, error = [], 0, "", [], 0, ""
    next_poll = 0
    curses.curs_set(1)
    stdscr.timeout(200)
    try:
        while True:
            if time.time() >= next_poll:
                next_poll = time.time() + 1
                try:
                    got = bot.get(bind, login, "/chat?after=%d" % last)
                    if not isinstance(got, dict):  # an old or broken program
                        raise ValueError
                    for x in got.get("lines") or []:
                        if isinstance(x, dict) and isinstance(x.get("time", 0), (int, float)):
                            lines.append("%s %s" % (time.strftime("%H:%M", time.localtime(
                                x.get("time", 0))), x.get("text", "")))
                    if isinstance(got.get("last"), int):
                        last = got["last"]
                    del lines[:-500]
                    if error.startswith("no answer"):
                        error = ""
                except urllib.error.HTTPError as e:
                    error = "API error %d (old program? u = update)" % e.code
                except (urllib.error.URLError, OSError, ValueError, OverflowError):
                    error = "no answer from API"
            stdscr.erase()
            h, w = stdscr.getmaxyx()
            put(stdscr, 0, 1, bot.name, COLORS["title"])
            put(stdscr, 0, len(bot.name) + 3,
                "console  Enter = send as bot, /cmd = command, Esc = back",
                COLORS["dim"])
            put(stdscr, 1, 0, "─" * w, COLORS["dim"])
            room = h - 5
            # wrap from the newest line back, only as many as fit
            rows = []
            for line in reversed(lines):
                if len(rows) >= max(room, 0):
                    break
                rows[:0] = wrap(line, w - 2)
            for i, line in enumerate(rows[-room:] if room > 0 else []):
                put(stdscr, 2 + i, 1, line)
            put(stdscr, h - 3, 0, "─" * w, COLORS["dim"])
            if error:
                put(stdscr, h - 3, 2, " %s " % error, COLORS["red"])
            put(stdscr, h - 2, 1, "> ", COLORS["cyan"] | curses.A_BOLD)
            shown = typed[-(w - 5):]
            put(stdscr, h - 2, 3, shown)
            put(stdscr, h - 1, 1, "%d/256" % len(typed), COLORS["dim"])
            try:
                stdscr.move(h - 2, min(w - 1, 3 + len(shown)))
            except curses.error:
                pass
            stdscr.refresh()
            try:
                k = stdscr.get_wch()  # a str for typed characters, an int for keys
            except curses.error:
                continue  # nothing typed
            if k in ("\x1b", 27):
                return None
            if k in ("\n", "\r", curses.KEY_ENTER):
                text = typed.strip()
                if not text:
                    continue
                try:
                    bot.post(bind, login, "/chat", text)
                    history.append(text)
                    typed, hpos, error = "", len(history), ""
                    next_poll = 0
                except urllib.error.HTTPError as e:
                    try:
                        error = json.loads(e.read().decode()).get("reason") or str(e.code)
                    except ValueError:
                        error = "API error %d" % e.code
                except (urllib.error.URLError, OSError) as e:
                    error = "not sent: %s" % e
            elif k in (curses.KEY_BACKSPACE, "\x7f", "\b"):
                typed = typed[:-1]
            elif k == curses.KEY_UP and history:
                hpos = max(0, hpos - 1)
                typed = history[hpos]
            elif k == curses.KEY_DOWN and history:
                hpos = min(len(history), hpos + 1)
                typed = history[hpos] if hpos < len(history) else ""
            elif isinstance(k, str) and k.isprintable() and len(typed) < 256:
                typed += k
    finally:
        curses.curs_set(0)
        stdscr.timeout(500)


def main_loop(stdscr, bots):
    curses.curs_set(0)
    init_colors()
    stdscr.timeout(500)
    stdscr.keypad(True)
    stop = threading.Event()

    def poller():
        while not stop.is_set():
            for b in list(bots):
                b.poll()
            stop.wait(POLL_S)

    threading.Thread(target=poller, daemon=True).start()
    threading.Thread(target=check_updates, daemon=True).start()
    sel, message, message_until = 0, "", 0
    pending = None  # an action picked on the info screen
    try:
        while True:
            if time.time() > message_until:
                message = ""
            draw(stdscr, bots, sel, message)
            k, pending = (pending, None) if pending else (stdscr.getch(), None)
            if k == -1:
                continue
            ch = chr(k).lower() if 0 <= k < 256 else ""
            bot = bots[sel] if bots else None

            def say(text):
                nonlocal message, message_until
                message, message_until = text, time.time() + 4

            if ch == "q" or k == 27:
                return
            if k in (curses.KEY_UP,) or ch == "k":
                sel = max(0, sel - 1)
            elif k in (curses.KEY_DOWN,) or ch == "j":
                sel = min(len(bots) - 1, sel + 1) if bots else 0
            elif ch.isdigit() and ch != "0" and int(ch) <= len(bots):
                sel = int(ch) - 1
            elif ch == "a":
                run_outside(stdscr, lambda: run_setup(["--add"]))
                bots[:] = find_bots(ARGS.home, ARGS.bot)
            elif ch == "u":
                update_menu(stdscr, lambda text, s_=sel: draw(stdscr, bots, s_, text))
                say("")
                if RELAUNCH:
                    return
                bots[:] = find_bots(ARGS.home, ARGS.bot)
            elif not bot:
                continue
            elif ch in "sxr" and ch:
                if bot.service is None:
                    say("%s: no systemd service" % bot.name)
                    continue
                verb = {"s": "start", "x": "stop", "r": "restart"}[ch]
                st = bot.status or {}
                # 2b2t without priority: a stop or restart starts the wait over
                queued = ch in "xr" and bool(st.get("server_queue") or st.get("queue_server"))
                if queued:
                    pos = (st.get("server_queue") or {}).get("position")
                    say("%s %s? %s: it requeues. y = yes" % (
                        verb, bot.name, "queue pos %s" % pos if pos else "queued before"))
                elif ch == "x":
                    say("stop %s? y = yes" % bot.name)
                if ch == "x" or queued:
                    draw(stdscr, bots, sel, message)
                    stdscr.timeout(-1)
                    sure = stdscr.getch()
                    stdscr.timeout(500)
                    if sure not in (ord("y"), ord("Y")):
                        say("not %s" % {"stop": "stopped", "restart": "restarted"}[verb])
                        continue
                r = subprocess.run(SYSTEMCTL + [verb, bot.unit], stdout=subprocess.PIPE,
                                   stderr=subprocess.STDOUT, universal_newlines=True)
                if r.returncode != 0:
                    hint = " (run with sudo)" if os.geteuid() != 0 else ""
                    say("couldn't %s %s%s" % (verb, bot.name, hint))
                else:
                    if bot.name in UPDATE["restart"]:  # it starts on the new program
                        UPDATE["restart"].remove(bot.name)
                    done = {"start": "started", "stop": "stopped", "restart": "restarted"}
                    say("%s %s" % (done[verb], bot.name))
                threading.Thread(target=bot.poll, daemon=True).start()
            elif ch == "i" or k in (10, 13, curses.KEY_ENTER):
                act = bot_info(stdscr, bot)
                pending = ord(act) if act else None
            elif ch == "c":
                why = console(stdscr, bot)
                if why:
                    say(why)
            elif ch == "l":
                run_outside(stdscr, lambda b=bot: show_log(b))
            elif ch == "e":
                run_outside(stdscr, lambda b=bot: edit_config(b))
            elif ch == "t":
                bot.texts_changed = False
                edit_texts(stdscr, bot)
                if bot.texts_changed:
                    run_outside(stdscr, lambda b=bot: restart_prompt(b))
            elif ch == "m":
                if bot.cfg().get("auth") != "microsoft":
                    say("%s: offline account, no sign-in" % bot.name)
                else:
                    run_outside(stdscr, lambda b=bot: run_setup(["--login", b.name]))
    finally:
        stop.set()


ARGS = None


def main(argv=None):
    global ARGS
    ap = argparse.ArgumentParser(prog="dripleaf", description="Watch and control pearl bots.")
    ap.add_argument("--home", default=os.environ.get("DRIPLEAF_HOME", "/opt/dripleaf"))
    ap.add_argument("--bot", action="append", default=[], metavar="NAME=CONFIG[:LOG]")
    ap.add_argument("--user", action="store_true", help=argparse.SUPPRESS)
    ap.add_argument("--once", action="store_true",
                    help="print the bots once, as text, and exit")
    ARGS = ap.parse_args(argv)
    if ARGS.user:
        SYSTEMCTL[:] = ["systemctl", "--user"]
        JOURNAL[:] = ["journalctl", "--user-unit"]
    bots = find_bots(ARGS.home, ARGS.bot)
    if needs_sudo(ARGS.home, bots):
        print("Can't read the bots without root. Run: sudo dripleaf")
        return 1
    if ARGS.once:
        for b in bots:
            b.poll()
            state, _, f, last, _ = b.view()
            print("%-14s %-8s queue %s  chambers %s  pearls %s  food %s  %s" % (
                b.name, state, f["queue"], f["chambers"], f["pearls"], f["food"], last))
        return 0
    os.environ.setdefault("ESCDELAY", "25")
    try:
        curses.wrapper(main_loop, bots)
    except KeyboardInterrupt:  # Ctrl+C quits like q, without a traceback
        return 130
    if RELAUNCH:  # the update replaced this program: start the new one
        me = os.path.realpath(__file__)
        os.execv(sys.executable, [sys.executable, me] + sys.argv[1:])
    return 0


if __name__ == "__main__":
    sys.exit(main())
