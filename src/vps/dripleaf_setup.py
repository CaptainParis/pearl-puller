#!/usr/bin/env python3
"""Dripleaf pearl puller setup.

Turns the ZenithProxy pearl bots on this server into Dripleaf pearl pullers,
or adds a new pearl puller. Safe to run again: it picks up where it stopped
and never deletes anything of ZenithProxy's.

    sudo dripleaf-setup              find ZenithProxy bots and move them over
    sudo dripleaf-setup --add        add a new bot
    sudo dripleaf-setup --login NAME sign a bot in to Microsoft again
    sudo dripleaf-setup --update     the newest dripleaf and pearl puller program
    sudo dripleaf-setup --verify     check every bot is running and online
    sudo dripleaf-setup --auto-update on|off   do that by itself once a day
    dripleaf-setup --dry-run         only show what would happen

Python 3.8+, standard library only.
"""

import argparse
import hashlib
import json
import os
import platform
import re
import secrets
import shlex
import shutil
import socket
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import uuid

VERSION = "1"
NIL_UUID = "00000000-0000-0000-0000-000000000000"
FIRST_API_PORT = 8095
RESERVED_PORTS = set(range(25600, 25608))
HUB_PORT = 8098
PEER_PORT_OFFSET = 100  # a bot's peer listener: its API port + this
SHELLS = {"bash", "sh", "dash", "zsh", "fish", "ksh", "tcsh", "csh", "ash"}
# never stopped, even when working in a ZenithProxy folder: closing these
# would close other people's terminals and sessions
KEEP = ("tmux", "screen", "SCREEN", "sshd", "systemd", "login", "su", "sudo", "PM2",
        "containerd", "dockerd", "docker", "cron", "crond", "init", "mosh-server")
# what ZenithProxy runs as: its launchers and the program itself
ZENITH_FILES = {"launch", "launch.sh", "launch.bat", "launcher-py.zip", "launcher.py",
                "ZenithProxy", "ZenithProxy.jar"}
# processes that can be ZenithProxy (an editor or `less` on launch.sh isn't)
RUNNERS = SHELLS | {"java", "python", "python3", "ZenithProxy", "node"}
DISCORD_HOOK = re.compile(
    r"https://(?:ptb\.|canary\.)?discord(?:app)?\.com/api/webhooks/\d+/[A-Za-z0-9_\-]+")
MC_NAME = re.compile(r"^[A-Za-z0-9_]{1,16}$")
SERVER_ADDR = re.compile(r"[A-Za-z0-9](?:[A-Za-z0-9.\-]*[A-Za-z0-9])?(?::(\d{1,5}))?")
WEBHOOK_EVENTS = ["connected", "disconnected", "pull_done", "pull_failed",
                  "chamber_added", "chamber_forgotten"]

# ------------------------------------------------------------------ output

COLOR = sys.stdout.isatty() and os.environ.get("NO_COLOR") is None


def _c(code, text):
    return "\033[%sm%s\033[0m" % (code, text) if COLOR else text


def say(text=""):
    print(text, flush=True)


def step(text):
    say("")
    say(_c("1;36", "== " + text))


def good(text):
    say(_c("32", "  ok  ") + text)


def note(text):
    say(_c("33", "  !   ") + text)


def info(text):
    say("      " + text)


class Stop(Exception):
    """A problem the admin has to fix: what went wrong and what to do."""

    def __init__(self, problem, fix):
        super().__init__(problem)
        self.problem, self.fix = problem, fix


# ------------------------------------------------------------------ context


class Ctx:
    """Where things go and whether we may change them.

    `root` puts every path under a test folder and turns every system
    command into a printed line (test mode). `dry` changes nothing at all.
    """

    def __init__(self, args):
        self.root = os.path.abspath(args.root) if args.root else ""
        self.dry = args.dry_run
        self.auto = getattr(args, "auto", False)
        self.yes = args.yes or self.auto
        self.network = not args.no_network
        self.search = [os.path.realpath(d) for d in args.search]
        self.opt = self.p("/opt/dripleaf")
        self.state_file = os.path.join(self.opt, "state.json")
        self.state = load_json(self.state_file, {"bots": {}, "zenith": {}})
        # where updates come from: as given, else as installed, else the default
        self.repo = args.repo or self.state.get("repo") or \
            os.environ.get("DRIPLEAF_REPO", "CaptainParis/dripleaf")
        self.ref = args.ref or self.state.get("ref") or os.environ.get("DRIPLEAF_REF", "main")
        self.self_pids = ancestors(os.getpid())

    def p(self, path):
        return self.root + path if self.root else path

    @property
    def test(self):
        return bool(self.root)

    def real(self, path):
        """A path as the system sees it (without the test folder)."""
        return path[len(self.root):] if self.root and inside(path, self.root) else path

    def bot_dir(self, name):
        return os.path.join(self.opt, "bots", name)

    def save_state(self):
        if not self.dry:
            write_json(self.state_file, self.state, mode=0o600)

    def change(self, cmd, **kw):
        """Run a command that changes the system (printed only in a test or
        dry run). Returns the CompletedProcess or None."""
        if self.dry or self.test:
            info(_c("2", "(%s) would run: %s" % ("dry run" if self.dry else "test mode",
                                                  " ".join(shlex.quote(c) for c in cmd))))
            return None
        return subprocess.run(cmd, **kw)

    def look(self, cmd):
        """Run a read-only command; its output, or None if it isn't there or
        failed. Not run in test mode (it would look at the real system)."""
        if self.test or not shutil.which(cmd[0]):
            return None
        try:
            r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                               universal_newlines=True, timeout=30)
        except (OSError, subprocess.TimeoutExpired):
            return None
        return r.stdout if r.returncode == 0 else None


# ------------------------------------------------------------------ files


def load_json(path, default=None):
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        return default
    except (OSError, ValueError):
        return default


def write_json(path, data, mode=0o644):
    write_text(path, json.dumps(data, indent=2) + "\n", mode)


def write_text(path, text, mode=0o644):
    """Write atomically: a crash leaves the old file or the new one."""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=".tmp-")
    try:
        with os.fdopen(fd, "w") as f:
            f.write(text)
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp, mode)
        os.replace(tmp, path)
    except BaseException:
        if os.path.exists(tmp):
            os.unlink(tmp)
        raise


def slug(text):
    s = re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")
    return s[:32] or "bot"


# ------------------------------------------------------------------ questions


def ask(ctx, question, default=""):
    if ctx.yes:
        return default
    hint = " [%s]" % default if default else ""
    try:
        answer = input(_c("1", "  ?   ") + question + hint + " ").strip()
    except EOFError:
        raise Stop("I couldn't read your answer (no keyboard input).",
                   "use a normal terminal, or --yes.") from None
    return answer or default


def ask_yes(ctx, question, default=True):
    while True:
        a = ask(ctx, question + (" (Y/n)" if default else " (y/N)"), "").lower()
        if not a:
            return default
        if a in ("y", "yes"):
            return True
        if a in ("n", "no"):
            return False
        info("Type y or n.")


def ask_pos(ctx, question, default=None):
    d = " ".join(str(v) for v in default) if default else ""
    while True:
        a = ask(ctx, question, d)
        if not a or a.lower() in ("none", "spawn"):
            return None
        nums = re.findall(r"-?\d+", a)
        if len(nums) != 3:
            info("Need 3 numbers, e.g. 100 64 -20 (none = its spot by the chambers).")
        elif not -64 <= int(nums[1]) <= 320:
            info("y must be -64..320, got %s." % nums[1])
        else:
            return [int(n) for n in nums]
        if ctx.yes:
            return None


def ask_name(ctx, default, taken):
    """A bot name not in `taken`."""
    while True:
        raw = ask(ctx, "Bot name:", default)
        name = slug(raw)
        if name in taken:
            if ctx.yes:
                raise Stop("there's already a bot called %s." % name,
                           "run it again without --yes and pick another name.")
            info("Name %s taken." % name)
            default = ""
            continue
        if name != raw.strip():
            info("Name: %s" % name)
        return name


def server_ok(text):
    m = SERVER_ADDR.fullmatch(text)
    return bool(m) and (not m.group(1) or 0 < int(m.group(1)) < 65536)


def ask_server(ctx, default=""):
    while True:
        s = ask(ctx, "Server (host or host:port):", default)
        s = re.sub(r"^[a-z]+://", "", s.strip(), flags=re.I).rstrip("/").replace(" ", "")
        if server_ok(s):
            return s
        if ctx.yes:
            raise Stop("a bot needs a server address, and --yes can't make one up.",
                       "run it again without --yes.")
        info("Bad address. Use host or host:port, e.g. play.example.com" if s
             else "Server needed.")
        default = ""


def ask_hook(ctx, default=""):
    """A Discord webhook link, or "" for none."""
    q = "Discord webhook URL (Enter = none):" if not default \
        else "Discord webhook URL (Enter = keep, none = remove):"
    hook = ask(ctx, q, default).strip()
    while hook and not DISCORD_HOOK.fullmatch(hook):
        if hook.lower() in ("none", "no", "skip", "-"):
            return ""
        info("Not a webhook URL (https://discord.com/api/webhooks/...).")
        hook = ask(ctx, "Webhook URL (Enter = none):", "").strip()
    return hook


def ask_players(ctx, offline, default=()):
    """Who may use the bot: (names, UUIDs); both empty for everyone."""
    d = ", ".join(default)
    while True:
        text = ask(ctx, "Allowed players, comma list (Enter = everyone):" if not d else
                   "Allowed players (Enter = keep, everyone = all):", d)
        if text.strip().lower() in ("", "everyone", "all", "none", "-"):
            return [], []
        names = [x.strip() for x in re.split(r"[,\s]+", text) if x.strip()]
        bad = [n for n in names if not MC_NAME.match(n)]
        if bad:
            info("Bad name: %s (letters, numbers, _, max 16)." % ", ".join(bad))
            if ctx.yes:
                return [], []
            continue
        found, missing = [], []
        for n in names:
            u = resolve_player(ctx, n, {}, offline)
            (found if u else missing).append((n, u))
        if missing:
            note("Not found on Mojang: %s" % ", ".join(n for n, _ in missing))
            if not ctx.yes and ask_yes(ctx, "Retype list?"):
                d = ", ".join(n for n, _ in found)
                continue
            info("Skipped. Add later: e in sudo dripleaf.")
        return [n for n, _ in found], sorted({u for _, u in found})


def show_plan(plan):
    """The answers for one bot, to be checked before anything is done."""
    say("")
    say(_c("1", "  Bot '%s'" % plan["name"]) +
        (_c("2", "  (from %s)" % plan["folder"]) if plan.get("folder") else ""))
    rows = [
        ("account", "%s (%s)" % (plan["account"], "offline" if plan["offline"] else
                                 "Microsoft, you sign in once with a link")),
        ("server", plan["server"]),
        ("stands at", " ".join(map(str, plan["home"])) if plan.get("home")
         else "where it logs in"),
        ("players", ", ".join(plan.get("players") or []) or
         "everyone (each pulls only their own pearls)"),
        ("Discord", "%d webhook link%s" % (len(plan["webhooks"]), "" if
                                           len(plan["webhooks"]) == 1 else "s")
         if plan["webhooks"] else "no notices"),
    ]
    if plan.get("attach"):
        rows.append(("pass-thru", "port %d for %s" % (plan["attach"]["port"],
                                                     ", ".join(plan["attach"]["names"][:8]))))
    if plan.get("public_chat"):
        rows.append(("commands", "whispers and public chat (like Pearl+)"))
    if plan.get("folder"):
        n, skipped = len(plan.get("chambers") or []), plan.get("skipped") or []
        rows.append(("pearls", "%d taken over from ZenithProxy%s" % (
            n, "; not taken: %s" % ", ".join(skipped[:6]) if skipped else "")))
    for k, v in rows:
        info("%-10s %s" % (k, v))


def settle(ctx, make):
    """Ask, show the answers, and ask again until they're right. `make`
    takes the previous plan (None the first time) and asks the questions."""
    plan = make(None)
    while True:
        show_plan(plan)
        if ask_yes(ctx, "Is this right?"):
            return plan
        info("Again. Enter keeps an answer.")
        plan = make(plan)


# ------------------------------------------------------------------ processes


def proc_info(pid):
    try:
        with open("/proc/%s/stat" % pid) as f:
            stat = f.read()
        comm = stat[stat.index("(") + 1:stat.rindex(")")]
        ppid = int(stat[stat.rindex(")") + 2:].split()[1])
        with open("/proc/%s/cmdline" % pid, "rb") as f:
            cmd = [a.decode(errors="replace") for a in f.read().split(b"\0") if a]
        try:
            cwd = os.readlink("/proc/%s/cwd" % pid)
        except OSError:
            cwd = ""
        try:
            exe = os.readlink("/proc/%s/exe" % pid)
        except OSError:
            exe = ""
        try:
            with open("/proc/%s/cgroup" % pid) as f:
                cgroup = f.read()
        except OSError:
            cgroup = ""
        uid = os.stat("/proc/%s" % pid).st_uid
        return {"pid": int(pid), "ppid": ppid, "comm": comm, "cmd": cmd, "cwd": cwd,
                "exe": exe, "cgroup": cgroup, "uid": uid}
    except (OSError, ValueError, IndexError):
        return None


def all_procs():
    out = {}
    for pid in os.listdir("/proc"):
        if pid.isdigit():
            p = proc_info(pid)
            if p:
                out[p["pid"]] = p
    return out


def ancestors(pid, procs=None):
    seen = []
    while pid and pid not in seen and len(seen) < 64:
        seen.append(pid)
        p = (procs or {}).get(pid) or proc_info(pid)
        if not p:
            break
        pid = p["ppid"]
    return seen


def user_name(uid):
    try:
        import pwd
        return pwd.getpwuid(uid).pw_name
    except (KeyError, ImportError):
        return ""


def inside(path, folder):
    return path == folder or path.startswith(folder.rstrip("/") + "/")


def is_zenith_proc(p, folder):
    """Whether this process is the ZenithProxy in `folder` itself: its
    program, or java / python / a shell running its launcher there. Anything
    else working in the folder (an editor, `less`, `tail -f`, someone's
    shell) is left alone."""
    if p["exe"] and inside(p["exe"], folder) and \
            os.path.basename(p["exe"]) in ZENITH_FILES:
        return True
    # a script run by its #! line has the script's name as comm, so look at
    # the program actually running (dash, python3.12, java...)
    runner = os.path.basename(p["exe"]) or p["comm"]
    if not runner.startswith(tuple(RUNNERS)) and p["comm"] not in ZENITH_FILES:
        return False
    cwd_in = inside(p["cwd"], folder)
    for a in p["cmd"][1:]:
        if a.startswith("-"):
            continue
        path = a if a.startswith("/") else os.path.normpath(os.path.join(p["cwd"] or "/", a))
        base = os.path.basename(path)
        if inside(path, folder) and (base in ZENITH_FILES or base.endswith(".jar")):
            return True
    # `java -jar ZenithProxy.jar`-style runs started from inside the folder
    return cwd_in and runner.startswith(("java", "ZenithProxy"))


def zenith_procs(folder, procs, skip):
    """Processes that belong to the ZenithProxy in `folder`: the program and
    its launchers (see is_zenith_proc), plus whatever they started."""
    roots = [p for p in procs.values()
             if p["pid"] not in skip and not p["comm"].startswith(KEEP)
             and is_zenith_proc(p, folder)]
    found = {p["pid"]: p for p in roots}
    # a script that keeps restarting it (`while true; do ./launch; done`) from
    # inside the folder: a non-interactive shell there, above the launcher
    for p in roots:
        parent = procs.get(p["ppid"])
        while parent and parent["pid"] not in skip and \
                not parent["comm"].startswith(KEEP) and \
                os.path.basename(parent["exe"] or parent["comm"]) in SHELLS and \
                inside(parent["cwd"], folder) and \
                any(not a.startswith("-") for a in parent["cmd"][1:]):
            found[parent["pid"]] = parent
            parent = procs.get(parent["ppid"])
    grew = True
    while grew:
        grew = False
        for p in procs.values():
            if p["ppid"] in found and p["pid"] not in found and p["pid"] not in skip \
                    and not p["comm"].startswith(KEEP):
                found[p["pid"]] = p
                grew = True
    return sorted(found.values(), key=lambda p: p["pid"])


def manager_of(p, procs):
    """How a process was started: systemd, docker, pm2, tmux, screen, or a
    plain terminal / nohup."""
    m = re.search(r"/([^/\n]+)\.service", p["cgroup"])
    if m and m.group(1).startswith("pm2-"):  # pm2 started at boot by `pm2 startup`
        return ("pm2", m.group(1)[4:])
    if m and not m.group(1).startswith(("user@", "session-", "dripleaf-")):
        return ("systemd", m.group(1) + ".service")
    for pid in ancestors(p["pid"], procs)[1:]:
        a = procs.get(pid)
        if not a:
            continue
        cmd = " ".join(a["cmd"])
        if a["comm"].startswith("tmux"):
            return ("tmux", "")
        if a["comm"].lower().startswith("screen"):
            m = re.search(r"-S\s*(\S+)", cmd)
            return ("screen", m.group(1) if m else "")
        if "PM2" in cmd or "pm2" in a["comm"].lower():
            return ("pm2", user_name(a["uid"]))
        if a["comm"].startswith("containerd-shim"):
            return ("docker", "")
    return ("terminal", "")


# ------------------------------------------------------------------ zenith


def is_zenith(folder):
    cfg = load_json(os.path.join(folder, "config.json"))
    if not isinstance(cfg, dict):
        return False
    markers = ("launch_config.json", "launcher", "launch", "launcher-py.zip", "launch.sh",
               "mc_auth_cache.json")
    has_marker = any(os.path.exists(os.path.join(folder, m)) for m in markers)
    has_shape = "authentication" in cfg or ("client" in cfg and "server" in cfg)
    return has_shape and (has_marker or "authentication" in cfg)


def find_zenith_folders(ctx):
    roots = [ctx.p(r) for r in ("/root", "/home", "/opt", "/srv", "/var/lib/docker/volumes")]
    found = []
    for top in roots:
        if not os.path.isdir(top):
            continue
        base_depth = top.rstrip("/").count("/")
        for dirpath, dirnames, filenames in os.walk(top):
            if inside(dirpath, ctx.opt):
                dirnames[:] = []
                continue
            depth = dirpath.count("/") - base_depth
            dirnames[:] = [d for d in dirnames if not d.startswith(".")
                           and d not in ("node_modules", "log", "logs", "replays", "maps",
                                         "plugins", "launcher", "proc", "sys")]
            if depth >= 4:
                dirnames[:] = []
            if "config.json" in filenames and is_zenith(dirpath):
                found.append(os.path.realpath(dirpath))
                # keep looking inside: a home folder with stray ZenithProxy
                # files can hold the real installs (~/zenith_a, ~/zenith_b)
    found += [os.path.realpath(d) for d in ctx.search if os.path.isdir(d) and is_zenith(d)]
    return shared_dropped(ctx, outer_dropped(sorted(set(found))))


def home_folders():
    """Every user's home folder (from /etc/passwd)."""
    try:
        import pwd
        return {os.path.normpath(u.pw_dir) for u in pwd.getpwall() if u.pw_dir}
    except ImportError:
        return set()


def is_shared_folder(ctx, folder):
    """A home folder (/root, /home/<user>, any user's home) or /, /opt,
    /srv, /home: other programs live there too, so it can't be taken as a
    ZenithProxy install (its services, cron lines and Java would match)."""
    real = os.path.normpath(ctx.real(folder))
    return real in ("/", "/root", "/home", "/opt", "/srv") or \
        re.match(r"^/home/[^/]+$", real) is not None or real in home_folders()


def shared_dropped(ctx, found):
    keep = []
    for f in found:
        if is_shared_folder(ctx, f):
            note("Skipped %s: ZenithProxy is right in a home or system folder. Move it into "
                 "its own folder (like %s/zenith), then run this again."
                 % (ctx.real(f), ctx.real(f).rstrip("/")))
        else:
            keep.append(f)
    return keep


def outer_dropped(found):
    """Drop a found folder that holds other found ones: it's a home folder
    with leftover ZenithProxy files, not an install. Its processes would be
    every ZenithProxy under it, so treating it as one would stop them all."""
    keep = []
    for f in found:
        inner = [g for g in found if g != f and inside(g, f)]
        if inner:
            info("Skipped %s: it holds other ZenithProxy folders (%s)."
                 % (f, ", ".join(os.path.basename(g) for g in inner)))
        else:
            keep.append(f)
    return keep


def adopt_halfway(ctx, folders):
    """A move that stopped halfway for a folder now skipped (outer_dropped)
    left a bot folder: hand its name to the inner install with the same
    account, so that move carries on in it instead of making name-2."""
    for outer, rec in list(ctx.state["zenith"].items()):
        name = rec.get("name")
        if outer in folders or rec.get("bot") or not name or name in ctx.state["bots"]:
            continue
        cfg = load_json(os.path.join(ctx.bot_dir(name), "config.json"))
        if not isinstance(cfg, dict):
            continue
        hits = [f for f in folders if inside(f, outer)
                and not ctx.state["zenith"].get(f, {}).get("name")
                and (read_zenith_or_skip(f, quiet=True) or {}).get("username", "").lower()
                == str(cfg.get("account", "")).lower()]
        if len(hits) == 1:
            # the bot never ran: set its settings aside (made from the
            # skipped folder's files), so the move writes them fresh from the
            # real install; a sign-in already there is kept
            if not ctx.dry:
                folder = ctx.bot_dir(name)
                for path in (os.path.join(folder, "config.json"),
                             bot_file(ctx, name, cfg, "chambers_file", "chambers.json")):
                    if os.path.isfile(path):
                        os.replace(path, path + ".halfway")
            ctx.state["zenith"].setdefault(hits[0], {})["name"] = name
            rec.pop("name", None)
            info("The unfinished move of '%s' carries on from %s." % (name, hits[0]))
    ctx.save_state()


def docker_zeniths(ctx):
    """ZenithProxy containers: {host folder: container info}."""
    out = {}
    listing = ctx.look(["docker", "ps", "-a", "--format", "{{.ID}}\t{{.Image}}\t{{.Names}}"])
    for line in (listing or "").splitlines():
        parts = line.split("\t")
        if len(parts) != 3 or "zenith" not in parts[1].lower():
            continue
        raw = ctx.look(["docker", "inspect", parts[0]])
        try:
            data = json.loads(raw)[0]
        except (TypeError, ValueError, IndexError):
            continue
        source = None
        for m in data.get("Mounts", []):
            if m.get("Destination", "").rstrip("/") == "/opt/ZenithProxy":
                source = m.get("Source")
        if not source:
            continue
        out[os.path.realpath(source)] = {
            "container": parts[2],
            "running": data.get("State", {}).get("Running", False),
            "restart": data.get("HostConfig", {}).get("RestartPolicy", {}).get("Name", ""),
            "env": data.get("Config", {}).get("Env", []) or [],
        }
    return out


def unit_files_for(ctx, folder):
    """systemd units that start the ZenithProxy in `folder`."""
    out = []
    for d in ("/etc/systemd/system", "/lib/systemd/system", "/usr/lib/systemd/system"):
        d = ctx.p(d)
        if not os.path.isdir(d):
            continue
        for name in sorted(os.listdir(d)):
            path = os.path.join(d, name)
            if not name.endswith(".service") or name.startswith("dripleaf-") \
                    or not os.path.isfile(path):
                continue
            try:
                text = open(path).read()
            except OSError:
                continue
            for line in text.splitlines():
                key, _, value = line.partition("=")
                if key.strip() in ("WorkingDirectory", "ExecStart") and \
                        any(names_folder(w.strip("'\";"), ctx.real(folder))
                            for w in value.split()):
                    out.append(name)
                    break
    return sorted(set(out))


NEVER_DISABLE = ("cron", "crond", "cronie", "anacron", "ssh", "sshd", "supervisor",
                 "supervisord", "rc-local", "containerd", "docker", "dbus", "snapd")


def unit_file_name(unit):
    """The file a unit comes from: zenith@a.service from zenith@.service."""
    m = re.match(r"^([^@]+@)[^@]*(\.service)$", unit)
    return m.group(1) + m.group(2) if m else unit


def shared_unit(unit):
    """A system service that starts many things (cron, ssh, supervisor...):
    a ZenithProxy started from cron or a script lives in its group too."""
    base = unit_file_name(unit)
    base = base[:-len(".service")] if base.endswith(".service") else base
    return base.rstrip("@") in NEVER_DISABLE or base.startswith(("getty", "systemd-"))


def template_instances(ctx, unit):
    """The enabled zenith@x.service units of a template zenith@.service."""
    out = set()
    top = ctx.p("/etc/systemd/system")
    for d in sorted(os.listdir(top)) if os.path.isdir(top) else []:
        if d.endswith(".wants") and os.path.isdir(os.path.join(top, d)):
            out.update(f for f in os.listdir(os.path.join(top, d))
                       if f != unit and unit_file_name(f) == unit)
    return sorted(out)


def only_this_zenith(ctx, unit, procs, mine):
    """An admin-made unit (in /etc/systemd/system, not a link to a packaged
    one) whose every process is this ZenithProxy or a shell / screen / tmux
    above it: turning it off turns off nothing else."""
    path = os.path.join(ctx.p("/etc/systemd/system"), unit_file_name(unit))
    if shared_unit(unit) or not os.path.isfile(path):
        return False
    target = os.path.realpath(path)
    if any(inside(target, d) or inside(target, ctx.p(d)) for d in ("/lib", "/usr/lib")):
        return False
    ok = {p["pid"] for p in mine}
    for p in mine:
        for pid in ancestors(p["pid"], procs)[1:]:
            a = procs.get(pid)
            if a and (os.path.basename(a["exe"] or a["comm"]) in SHELLS
                      or a["comm"].lower().startswith(("screen", "tmux"))):
                ok.add(pid)
    group = re.compile(r"/%s(/|$)" % re.escape(unit), re.M)
    return all(p["pid"] in ok for p in procs.values() if group.search(p["cgroup"]))


# script lines that are part of starting ZenithProxy
ZENITH_START = re.compile(r"(^|[\s/'\"])(launch(\.sh)?|launcher\.py|launcher-py\.zip|"
                          r"ZenithProxy[^\s/]*\.jar)([\s'\";&|)]|$)")
# harmless whatever follows (writes to /proc, /sys, /etc are caught below)
SETUP_LINE = re.compile(r"^(cd|export|set|sleep|ulimit|umask|exit|echo|printf|trap|for|done|fi|"
                        r"true|wait|tee)(\s|$)")
# the rest of the line is a command of its own, judged the same way
WRAPPER = re.compile(r"^(do|then|else|exec|nohup|screen|tmux|while|until|if|!)(\s+|$)")
# a plain variable line (JAVA_OPTS="-Xmx2G -Xms1G")
VAR_LINE = re.compile(r"""^(export\s+)?[A-Za-z_][A-Za-z0-9_]*=("[^"]*"|'[^']*'|\S*)$""")
# a line that changes the system: never "part of starting ZenithProxy"
# anywhere in a line: a hidden command, or a write to the system's files
SYSTEM_WRITE = re.compile(r"\$\(|`|(^|\s)tee(\s+-\S+)*\s+/(proc|sys|etc|dev)/|>\s*/(proc|sys|etc|dev)/")
SYSTEM_JOB = re.compile(r"(^|\s)(iptables\S*|ip6tables\S*|nft\S*|mount|umount|ufw|firewall-cmd|"
                        r"sysctl|modprobe|swapon|ip|route|chmod|chown|rm|mkdir|cp|mv|ln|"
                        r"systemctl|service|docker|apt|apt-get|dnf|yum)(\s|$)")


def start_lines(ctx, path):
    """The unit's start commands, with the text of a script they run (also
    `bash script.sh`): [(line, read)], read = a script it runs was read."""
    try:
        text = open(path, errors="replace").read()
    except OSError:
        return []
    lines = []
    for line in text.splitlines():
        key, _, value = line.strip().partition("=")
        if key.strip() not in ("ExecStart", "ExecStartPre", "ExecStartPost"):
            continue
        words = value.split()
        if not words:
            continue
        at = len(lines)
        lines.append((value.strip(), False))
        exe = words[0].lstrip("-@+!:")
        if os.path.basename(exe) in SHELLS:
            args = [w for w in words[1:] if not w.startswith("-")]
            exe = args[0] if args else ""
        script = ctx.p(exe) if exe.startswith("/") else ""
        try:
            if script and os.path.isfile(script) and os.path.getsize(script) < 64 * 1024:
                with open(script, "rb") as f:
                    body = f.read()
                if b"\0" not in body:
                    lines[at] = (lines[at][0], True)
                    lines.extend((l, False) for l in body.decode("utf-8", "replace").splitlines())
        except OSError:
            pass
    return lines


def confirm_unit_off(ctx, unit, folder):
    """A unit found only through ZenithProxy's processes: show what it runs
    and ask. Suggested yes only when it does nothing but start ZenithProxy (a
    boot unit that also sets firewall rules or mounts a disk would stop
    those too)."""
    path = os.path.join(ctx.p("/etc/systemd/system"), unit_file_name(unit))
    found = [(l.strip(), read) for l, read in start_lines(ctx, path)]
    found = [(l, read) for l, read in found if l and not l.startswith("#")]
    lines = [l for l, _ in found]
    names = {folder.rstrip("/"), ctx.real(folder).rstrip("/")}

    def part_of_start(line):
        # "cd /root/zenith && ./launch": every part must be
        if SYSTEM_WRITE.search(line):
            return False
        parts = re.split(r"&&|\|\|?|;", line)
        if len(parts) > 1:
            return all(not p.strip() or part_of_start(p.strip()) for p in parts)
        # "/bin/sleep 10" counts as "sleep 10"
        first, _, rest = line.lstrip("-@+:").partition(" ")
        bare = (os.path.basename(first) + " " + rest).strip()
        wrapped = WRAPPER.match(bare)
        if wrapped:
            rest = bare[wrapped.end():].strip()
            return not rest or part_of_start(rest)
        if re.match(r"^(chmod|chown)\s", bare):
            # "chmod +x launch": only ZenithProxy's own files
            words = bare.split()
            args = [a for a in words[1:] if not a.startswith("-")]
            if words[0] == "chmod":
                targets = [a for a in args
                           if not re.match(r"^([0-7]{3,4}|[ugoa]*[=+-][rwxXst]+)$", a)]
            else:
                targets = args[1:]  # past the owner
            return bool(targets) and all(ZENITH_START.search(" " + a) or about_zenith(a)
                                         for a in targets)
        if SYSTEM_JOB.search(bare):
            return False
        return SETUP_LINE.match(bare) or VAR_LINE.match(bare) or ZENITH_START.search(line) \
            or about_zenith(line)

    def about_zenith(line):
        return any(re.search(re.escape(n) + r"(/|[\s'\";&|)]|$)", line) for n in names)
    only = bool(found) and all(read or part_of_start(l) for l, read in found)
    say("")
    info("Service %s starts this ZenithProxy. It runs:" % unit)
    for l in lines[:12]:
        info("  " + l[:100])
    if len(lines) > 12:
        info("  ... (%d more lines)" % (len(lines) - 12))
    return ask_yes(ctx, "Turn off %s? Anything else it does at boot stops too." % unit,
                   default=only)


def names_folder(word, folder):
    """`word` is the folder itself or one of ZenithProxy's files in it (a
    unit for /root/zenith-old or /root/other.sh doesn't count)."""
    word = os.path.normpath(word.lstrip("-@+!"))
    if word == folder.rstrip("/"):
        return True
    return inside(word, folder) and (os.path.basename(word) in ZENITH_FILES
                                     or word.endswith(".jar"))


def mentions_folder(line, folder):
    """The folder appears in the line as a whole path (not /root/zenith2
    for /root/zenith)."""
    # a path may start with systemd's -, @, + or ! (ExecStart=-/root/zenith/launch)
    return re.search(r"(?:^|[^\w.\-/])[-@+!]*%s(?![\w.\-])" % re.escape(folder.rstrip("/")),
                     line) is not None


def other_autostarts(ctx, folders):
    """Lines that look like they start a ZenithProxy at boot but don't name
    one of `folders` (relative paths, ~, wrapper scripts, user units,
    rc.local), so they weren't turned off. Only reported, never changed."""
    files = cron_files(ctx) + [ctx.p("/etc/rc.local")]
    for home in [ctx.p("/root")] + [os.path.join(ctx.p("/home"), h) for h in
                                    (os.listdir(ctx.p("/home"))
                                     if os.path.isdir(ctx.p("/home")) else [])]:
        d = os.path.join(home, ".config/systemd/user")
        if os.path.isdir(d):
            files += [os.path.join(d, f) for f in sorted(os.listdir(d))
                      if f.endswith(".service")]
    words = re.compile(r"(?<![\w.\-])(launch|launch\.sh|launcher-py\.zip|ZenithProxy"
                       r"|ZenithProxy\.jar)(?![\w.\-])")
    out = []
    for path in files:
        try:
            lines = open(path).read().splitlines()
        except OSError:
            continue
        for line in lines:
            t = line.strip()
            if t and not t.startswith("#") and words.search(t) and \
                    not any(mentions_folder(t, ctx.real(f)) for f in folders) and \
                    not mentions_folder(t, "/opt/dripleaf") and \
                    ("@reboot" in t or path.endswith((".service", "rc.local"))):
                out.append((path, line))
    return out


def cron_files(ctx):
    files = [ctx.p("/etc/crontab")]
    for d in ("/etc/cron.d", "/var/spool/cron/crontabs", "/var/spool/cron"):
        d = ctx.p(d)
        if os.path.isdir(d):
            files += [os.path.join(d, f) for f in sorted(os.listdir(d))
                      if os.path.isfile(os.path.join(d, f))]
    return files


def cron_lines_for(ctx, folder):
    """(file, line) for every active cron line that mentions the folder."""
    out = []
    for path in cron_files(ctx):
        try:
            lines = open(path).read().splitlines()
        except OSError:
            continue
        for line in lines:
            if not line.lstrip().startswith("#") and mentions_folder(line, ctx.real(folder)):
                out.append((path, line))
    return out


def player_entries(node, out):
    """Every {username, uuid} pair anywhere in ZenithProxy's config
    (whitelist, friends, spectators...): name -> UUID."""
    if isinstance(node, dict):
        name, u = node.get("username"), node.get("uuid")
        if isinstance(name, str) and isinstance(u, str):
            out.setdefault(name.lower(), u)
        for v in node.values():
            player_entries(v, out)
    elif isinstance(node, list):
        for v in node:
            player_entries(v, out)
    return out


def dig(cfg, *keys, default=None):
    for k in keys:
        if not isinstance(cfg, dict) or k not in cfg:
            return default
        cfg = cfg[k]
    return cfg


def read_zenith(folder, docker=None):
    """What we take over from one ZenithProxy install."""
    cfg = load_json(os.path.join(folder, "config.json"), {})
    if not isinstance(cfg, dict):
        cfg = {}
    auth = cfg.get("authentication", {}) if isinstance(cfg.get("authentication"), dict) else {}
    kind = str(auth.get("accountType", "device_code")).lower()
    username = auth.get("username")
    username = username if isinstance(username, str) and username else "Unknown"
    email = auth.get("email")
    email = email if isinstance(email, str) else ""
    address = dig(cfg, "client", "server", "address", default="2b2t.org")
    address = address if isinstance(address, str) and address else "2b2t.org"
    try:
        port = int(dig(cfg, "client", "server", "port", default=25565) or 25565)
    except (TypeError, ValueError):
        port = 25565
    server = address if port == 25565 else "%s:%s" % (address, port)
    wl = dig(cfg, "server", "extra", "whitelist", default={}) or {}
    if not isinstance(wl, dict):
        wl = {}
    try:
        proxy_port = int(dig(cfg, "server", "bind", "port", default=25565))
    except (TypeError, ValueError):
        proxy_port = None
    whitelist = []
    if wl.get("enable", True):
        for e in wl.get("whitelist", []) or []:
            if isinstance(e, dict) and isinstance(e.get("uuid"), str) and e["uuid"]:
                whitelist.append({"name": str(e.get("username", "?")), "uuid": e["uuid"]})
    pearls = []
    for p in dig(cfg, "client", "extra", "pearlLoader", "pearls", default=[]) or []:
        if isinstance(p, dict) and all(isinstance(p.get(k), int) for k in "xyz"):
            pearls.append({"id": str(p.get("id", "")), "pos": [p["x"], p["y"], p["z"]]})
    waypoints = [w for w in dig(cfg, "client", "extra", "waypoints", "waypoints", default=[]) or []
                 if isinstance(w, dict) and all(isinstance(w.get(k), int) for k in "xyz")]
    hooks = set(DISCORD_HOOK.findall(json.dumps(cfg)))
    for e in (docker or {}).get("env", []):
        hooks.update(DISCORD_HOOK.findall(e))
    return {
        "folder": folder,
        "offline": kind == "offline",
        "kind": kind,
        "username": username,
        "email": email if email and email != "not@set.com" else "",
        "server": server,
        "whitelist": whitelist,
        "names": player_entries(cfg, {}),
        "pearls": pearls,
        "waypoints": waypoints,
        "webhooks": sorted(hooks),
        "discord_bot": bool(dig(cfg, "discord", "enable", default=False)),
        # ZenithProxy's own server, for logging in as the bot ("pass-through")
        "proxy_port": proxy_port if dig(cfg, "server", "enabled", default=True) is not False
        and docker is None and proxy_port and 0 < proxy_port < 65536 else None,
        "proxy_open": not wl.get("enable", True),
        # the Pearl+ plugin's players (None: no Pearl+), who say "load <base>"
        # in public chat or whispers
        "pearl_plus": pearl_plus_players(folder),
    }


def read_zenith_or_skip(folder, docker=None, quiet=False):
    """read_zenith, or None (with a note) when its config.json has odd
    values we can't use: that folder is skipped, the others go on."""
    try:
        return read_zenith(folder, docker)
    except (TypeError, ValueError, KeyError, AttributeError) as e:
        if not quiet:
            note("Skipped %s: its config.json has values I can't read (%s)."
                 % (folder, type(e).__name__))
        return None


def offline_uuid(name):
    """The UUID an offline-mode server gives a name (Java's
    UUID.nameUUIDFromBytes("OfflinePlayer:" + name))."""
    digest = bytearray(hashlib.md5(("OfflinePlayer:" + name).encode()).digest())
    digest[6] = (digest[6] & 0x0F) | 0x30
    digest[8] = (digest[8] & 0x3F) | 0x80
    return str(uuid.UUID(bytes=bytes(digest)))


def mojang_uuid(ctx, name):
    if not ctx.network or not MC_NAME.match(name):
        return None
    url = "https://api.mojang.com/users/profiles/minecraft/" + name
    try:
        req = urllib.request.Request(url, headers={"User-Agent": "dripleaf-setup"})
        with urllib.request.urlopen(req, timeout=10) as r:
            data = json.loads(r.read().decode())
        return str(uuid.UUID(data["id"]))
    except (urllib.error.URLError, ValueError, KeyError, OSError):
        return None


def resolve_player(ctx, name, names, offline):
    """A player name to a UUID: from ZenithProxy's own lists, then the
    offline-mode formula (offline servers) or Mojang."""
    if name.lower() in names:
        return names[name.lower()]
    if not MC_NAME.match(name):
        return None
    if offline:
        return offline_uuid(name)
    return mojang_uuid(ctx, name)


def pearl_plus_configs(folder):
    """The Pearl+ plugin's settings files (with autoLoad.allowed), wherever
    ZenithProxy keeps them in its folder."""
    base = folder.rstrip("/").count("/")
    for dirpath, dirnames, filenames in os.walk(folder):
        dirnames[:] = [d for d in dirnames if not d.startswith(".")
                       and d not in ("log", "logs", "replays", "maps", "launcher", "libs")]
        if dirpath.count("/") - base >= 3:
            dirnames[:] = []
        for f in filenames:
            path = os.path.join(dirpath, f)
            try:
                if not f.endswith(".json") or os.path.getsize(path) > 5 * 1024 * 1024:
                    continue
            except OSError:
                continue
            cfg = load_json(path)
            if isinstance(dig(cfg, "autoLoad", "allowed"), dict):
                yield cfg


def pearl_plus_players(folder):
    """The players the Pearl+ plugin lets load pearls (pp allow, base
    access): sorted UUIDs, or None when the plugin isn't there or is off."""
    found, players = False, set()
    for cfg in pearl_plus_configs(folder):
        if dig(cfg, "autoLoad", "enabled", default=True) is False:
            continue
        found = True
        for key in ("allowed", "baseAccess"):
            listed = dig(cfg, "autoLoad", key, default={})
            for who in listed if isinstance(listed, (dict, list)) else ():
                try:
                    players.add(str(uuid.UUID(str(who))))
                except ValueError:
                    pass
    return sorted(players) if found else None


def pearl_plus_owners(folder):
    """Owners of the Pearl+ plugin's auto-detected pearls ("auto-<hash>"
    ids, which don't name anyone): {id: (owner uuid, alias, [x, y, z])}, from the
    plugin's settings file (autoDetect.registered)."""
    out = {}
    for cfg in pearl_plus_configs(folder):
        reg = dig(cfg, "autoDetect", "registered")
        allowed = dig(cfg, "autoLoad", "allowed")
        if not isinstance(reg, dict):
            continue
        # only pearls the owner may still load: "pp deny" drops the
        # player's allowed entry but keeps the registered record
        ok = set()
        for who, entries in allowed.items():
            try:
                who = str(uuid.UUID(str(who)))
            except ValueError:
                continue
            for e in entries if isinstance(entries, list) else []:
                if isinstance(e, str) and e.strip():
                    ok.add((who, e.strip().split("=", 1)[-1]))
        for pid, rec in reg.items():
            try:
                owner = str(uuid.UUID(str(rec.get("owner"))))
                pos = [int(rec["x"]), int(rec["y"]), int(rec["z"])]
            except (AttributeError, ValueError, KeyError, TypeError):
                continue
            if (owner, pid) not in ok:
                continue
            alias = rec.get("alias")
            out[pid] = (owner, alias if isinstance(alias, str) and alias else None, pos)
    return out


def import_pearls(ctx, z):
    """ZenithProxy pearl loader entries to imported chambers. Returns
    (chambers, skipped ids). The owner is the player the id names. Names on
    ZenithProxy's own lists (whitelist, friends...) are taken as they are;
    any other name could be a stranger's account (an id like "base" or
    "stash"), so the admin has to confirm it."""
    chambers, skipped = [], []
    plus = pearl_plus_owners(z["folder"])
    for p in z["pearls"]:
        pid = p["id"].strip()
        if pid in plus and plus[pid][2] == list(p["pos"]):
            # recorded by the Pearl+ plugin when it saw the owner's pearl
            # (and still allowed; same spot, as the plugin itself checks)
            owner, label, _ = plus[pid]
            chambers.append({
                "pos": p["pos"], "trapdoor": p["pos"], "owner": owner, "pearl_uuid": NIL_UUID,
                "label": label, "seen_at": int(time.time()),
            })
            continue
        m = re.match(r"^([A-Za-z0-9_]{1,16})[\s\-:/.]+([A-Za-z0-9_\-]{1,32})$", pid)
        # "Steve", or "Steve-base" / "Steve base": a name and a label
        tries = [(pid, None)] + ([(m.group(1), m.group(2))] if m else [])
        owner = label = None
        for who, lab in tries:
            if who.lower() in z["names"]:
                owner, label = z["names"][who.lower()], lab
                break
        if not owner:
            for who, lab in tries:
                if not MC_NAME.match(who):
                    continue
                if not ask_yes(ctx, "Pearl '%s': owner unknown. Assign to player %s?" % (pid, who),
                               default=False):
                    continue
                owner = resolve_player(ctx, who, {}, z["offline"])
                if owner:
                    label = lab
                    break
                note("Couldn't look up the player %s." % who)
        if not owner:
            skipped.append(pid)
            continue
        chambers.append({
            "pos": p["pos"], "trapdoor": p["pos"], "owner": owner, "pearl_uuid": NIL_UUID,
            "label": label, "seen_at": int(time.time()),
        })
    return chambers, skipped


# ------------------------------------------------------------------ configs


def used_ports(ctx):
    ports = set(RESERVED_PORTS) | {HUB_PORT}
    bots = os.path.join(ctx.opt, "bots")
    if os.path.isdir(bots):
        for name in os.listdir(bots):
            api = dig(load_json(os.path.join(bots, name, "config.json"), {}), "api") or {}
            for key in ("bind", "peer_bind"):
                bind = api.get(key) if isinstance(api, dict) else None
                if isinstance(bind, str) and bind.rsplit(":", 1)[-1].isdigit():
                    port = int(bind.rsplit(":", 1)[1])
                    # a bot's peer port is its API port + PEER_PORT_OFFSET
                    ports |= {port, port + PEER_PORT_OFFSET} if key == "bind" else {port}
    for table in ("/proc/net/tcp", "/proc/net/tcp6"):
        try:
            for line in open(table).read().splitlines()[1:]:
                f = line.split()
                if f[3] == "0A":  # listening
                    ports.add(int(f[1].rsplit(":", 1)[1], 16))
        except (OSError, IndexError, ValueError):
            pass
    return ports


def next_port(ctx, taken):
    """A free API port whose peer port (port + PEER_PORT_OFFSET, opened by
    --hub) is free too."""
    port = FIRST_API_PORT
    while port in taken or port + PEER_PORT_OFFSET in taken:
        port += 1
    taken.update((port, port + PEER_PORT_OFFSET))
    return port


def make_config(plan, port):
    cfg = {
        "server": plan["server"],
        "account": plan["account"],
        "auth": "offline" if plan["offline"] else "microsoft",
        "auth_cache": "azalea-auth.json",
    }
    if plan.get("home"):
        cfg["home"] = plan["home"]
    cfg["whitelist"] = plan.get("whitelist", [])
    cfg["chambers_file"] = "chambers.json"
    cfg["api"] = {
        "enabled": True,
        "bind": "127.0.0.1:%d" % port,
        "users": {},
        "admin_password": secrets.token_urlsafe(24),
    }
    cfg["webhooks"] = [{"url": u, "format": "discord", "events": WEBHOOK_EVENTS}
                       for u in plan.get("webhooks", [])]
    if plan.get("attach"):
        # ZenithProxy's port and whitelist: only those players (online auth)
        cfg["attach"] = attach_config(plan["attach"]["port"], plan["attach"]["allow"])
    cfg["chat"] = chat_config(plan.get("public_chat"))
    return cfg


def chat_config(public):
    """Live servers: commands and answers by whisper only; with public (bots
    that had Pearl+) commands in public chat too, still answered by whisper
    (one way for every message, no bot spam in public chat)."""
    if public:
        # Pearl+'s word (and pull), so "home" or "tp" said in a chat never pulls
        # 2b2t sends public chat as plain "<Name> text" lines; Pearl+ took them
        return {"public_commands": True, "public_system_chat": True,
                "reply_to": "whisper", "notify_to": "whisper",
                "commands": {"pull": ["load", "pull"], "label": ["label"], "forget": ["forget"]}}
    return {"public_commands": False, "reply_to": "whisper", "notify_to": "whisper"}


def attach_config(port, allow):
    """Pass-through on ZenithProxy's port: only these players, checked with
    Mojang (online auth)."""
    ok = set()
    for u in allow:
        try:
            ok.add(str(uuid.UUID(str(u))))
        except ValueError:
            pass  # one bad entry would stop the bot from starting
    return {"bind": "0.0.0.0:%d" % port, "allow_public_bind": True,
            "client_auth": "online", "allow": sorted(ok), "refresh": "on"}


def masked(cfg):
    c = json.loads(json.dumps(cfg))
    if c.get("api", {}).get("admin_password"):
        c["api"]["admin_password"] = "(random, hidden)"
    for h in c.get("webhooks", []):
        h["url"] = h["url"][:48] + "...(hidden)"
    return c


def unit_text(ctx, name):
    d = "/opt/dripleaf"
    return """[Unit]
Description=Dripleaf pearl puller ({name})
After=network-online.target
Wants=network-online.target

[Service]
User=dripleaf
Group=dripleaf
WorkingDirectory={d}/bots/{name}
ExecStart={d}/bin/pearl_puller config.json
Environment=RUST_LOG=warn
Restart=always
RestartSec=15
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths={d}/bots/{name}

[Install]
WantedBy=multi-user.target
""".format(name=name, d=d)


# ------------------------------------------------------------------ program


def arch():
    m = platform.machine().lower()
    return {"amd64": "x86_64", "arm64": "aarch64"}.get(m, m)


def binary(ctx):
    return os.path.join(ctx.opt, "bin", "pearl_puller")


def as_bot(ctx, cmd):
    """`cmd` run as the bots' user, not root: the config it reads belongs
    to that user (a changed config must not make root write files)."""
    if ctx.test or os.geteuid() != 0:
        return cmd
    try:
        import pwd
        pwd.getpwnam("dripleaf")
    except KeyError:
        return cmd
    if shutil.which("setpriv"):
        return ["setpriv", "--reuid=dripleaf", "--regid=dripleaf", "--init-groups", "--"] + cmd
    if shutil.which("runuser"):
        return ["runuser", "-u", "dripleaf", "--"] + cmd
    return cmd


def check_config(ctx, folder):
    """Ask the program itself whether the config is right."""
    if ctx.dry or not os.path.exists(binary(ctx)):
        return True
    r = subprocess.run(as_bot(ctx, [binary(ctx), "config.json", "--check"]), cwd=folder,
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                       universal_newlines=True)
    if r.returncode != 0:
        raise Stop("the settings for %s aren't valid: %s" % (os.path.basename(folder),
                                                             r.stdout.strip()),
                   "fix or delete %s/config.json." % folder)
    return True


class NoAnswer(Exception):
    """GitHub couldn't be asked (no connection, rate limit, a cut-off
    download). Updates keep what's installed and try again next time."""


def version_key(tag):
    """pearl-puller-v0.10.2 sorts after pearl-puller-v0.9.0."""
    return tuple(int(x) if x.isdigit() else -1
                 for x in re.split(r"[.\-+]", tag[len("pearl-puller-v"):]))


def latest_tag(ctx):
    """The newest pearl puller release (tags pearl-puller-v*; the repository
    may have other releases too), or None if there's none. Drafts (a release
    still being built) and prereleases don't count. Raises NoAnswer."""
    url = "https://api.github.com/repos/%s/releases?per_page=100" % ctx.repo
    try:
        req = urllib.request.Request(url, headers={"User-Agent": "dripleaf-setup",
                                                   "Accept": "application/vnd.github+json"})
        with urllib.request.urlopen(req, timeout=30) as r:
            releases = json.loads(r.read().decode())
    except urllib.error.HTTPError as e:
        if e.code == 404:  # no such repository
            return None
        raise NoAnswer("GitHub said %s" % e.code) from None
    except (urllib.error.URLError, OSError, ValueError) as e:
        raise NoAnswer(str(e)) from None
    tags = [str(rel.get("tag_name", "")) for rel in releases if isinstance(rel, dict)
            and not rel.get("draft") and not rel.get("prerelease")] \
        if isinstance(releases, list) else []
    tags = [t for t in tags if t.startswith("pearl-puller-v")]
    return max(tags, key=version_key) if tags else None


def channel(ctx, args):
    """Where the tools and the program come from: ("release", TAG), the
    newest pearl puller release, or ("branch", REF) with --from-source, a
    branch other than main, or a repository without releases. None when
    GitHub couldn't be asked. Asked once per run."""
    if getattr(args, "from_source", False) or ctx.ref != "main":
        return "branch", ctx.ref
    if not hasattr(ctx, "_channel"):
        try:
            tag = latest_tag(ctx) if ctx.network else None
            ctx._channel = ("release", tag) if tag else \
                ("branch", ctx.ref) if ctx.network else None
        except NoAnswer:
            ctx._channel = None
    return ctx._channel


def program_runs(path):
    """The program starts on this system (a download built for a newer Linux
    fails with "GLIBC_2.xx not found"). Returns None or the error text."""
    try:
        r = subprocess.run([path, "--check", "/nonexistent/dripleaf-probe.json"],
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                           universal_newlines=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired) as e:
        return str(e)
    out = r.stdout.strip()
    if r.returncode in (126, 127) or "GLIBC" in out or "error while loading" in out:
        return out.splitlines()[-1] if out else "exit code %d" % r.returncode
    return None


def download_release(ctx, tag):
    """The ready-made program from the GitHub release `tag`, or None if the
    release has none for this architecture. Raises NoAnswer."""
    name = "pearl_puller-%s-linux.tar.gz" % arch()
    url = "https://github.com/%s/releases/download/%s/%s" % (ctx.repo, tag, name)
    try:
        req = urllib.request.Request(url, headers={"User-Agent": "dripleaf-setup"})
        with urllib.request.urlopen(req, timeout=120) as r:
            data = r.read()
        req = urllib.request.Request(url + ".sha256", headers={"User-Agent": "dripleaf-setup"})
        with urllib.request.urlopen(req, timeout=30) as r:
            want = r.read().decode().split()[0].lower()
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return None
        raise NoAnswer("GitHub said %s" % e.code) from None
    except (urllib.error.URLError, OSError, IndexError) as e:
        raise NoAnswer(str(e)) from None
    if hashlib.sha256(data).hexdigest() != want:
        raise NoAnswer("the download didn't match its checksum")
    tmp = tempfile.mkdtemp(dir=ctx.opt)
    archive = os.path.join(tmp, name)
    with open(archive, "wb") as f:
        f.write(data)
    with tarfile.open(archive) as t:
        member = next((m for m in t.getmembers()
                       if m.isfile() and os.path.basename(m.name) == "pearl_puller"), None)
        if member is None:
            shutil.rmtree(tmp, ignore_errors=True)
            return None
        member.name = "pearl_puller"
        t.extract(member, tmp)
    return os.path.join(tmp, "pearl_puller")


def meminfo():
    out = {}
    try:
        for line in open("/proc/meminfo"):
            k, v = line.split(":")
            out[k] = int(v.split()[0]) // 1024  # MiB
    except (OSError, ValueError):
        pass
    return out


def install_build_tools(ctx):
    need = [t for t in ("git", "cc", "curl") if not shutil.which(t)]
    if not need:
        return
    if not ask_yes(ctx, "I need to install a few build tools (%s). OK?" % ", ".join(need)):
        raise Stop("the build tools aren't installed.",
                   "install git, gcc, curl.")
    if shutil.which("apt-get"):
        env = dict(os.environ, DEBIAN_FRONTEND="noninteractive")
        cmds = [["apt-get", "update", "-qq"],
                ["apt-get", "install", "-y", "-qq", "build-essential", "git", "curl",
                 "pkg-config"]]
    elif shutil.which("dnf"):
        env, cmds = None, [["dnf", "install", "-y", "-q", "gcc", "make", "git", "curl"]]
    elif shutil.which("yum"):
        env, cmds = None, [["yum", "install", "-y", "-q", "gcc", "make", "git", "curl"]]
    elif shutil.which("pacman"):
        env, cmds = None, [["pacman", "-Sy", "--noconfirm", "base-devel", "git", "curl"]]
    elif shutil.which("apk"):
        env, cmds = None, [["apk", "add", "-q", "build-base", "git", "curl"]]
    else:
        raise Stop("I don't know how to install software on this system.",
                   "install git, gcc, curl.")
    for cmd in cmds:
        r = ctx.change(cmd, env=env)
        if r is not None and r.returncode != 0:
            raise Stop("installing the build tools failed (%s)." % " ".join(cmd),
                       "check network and package manager.")


def build_from_source(ctx, ref):
    """rustup + cargo build, all inside /opt/dripleaf. Returns the program."""
    install_build_tools(ctx)
    rust = os.path.join(ctx.opt, "rust")
    env = dict(os.environ, RUSTUP_HOME=os.path.join(rust, "rustup"),
               CARGO_HOME=os.path.join(rust, "cargo"))
    env.pop("RUSTUP_TOOLCHAIN", None)
    env["PATH"] = os.path.join(rust, "cargo", "bin") + ":" + env.get("PATH", "")
    # rustup runs its installer from TMPDIR, and many VPSes mount /tmp noexec
    env["TMPDIR"] = os.path.join(rust, "tmp")
    os.makedirs(env["TMPDIR"], exist_ok=True)
    logs = os.path.join(ctx.opt, "logs")
    os.makedirs(logs, exist_ok=True)
    log_path = os.path.join(logs, "build.log")
    log = open(log_path, "a")

    def run(cmd, what, cwd=None):
        log.write("\n$ %s\n" % " ".join(cmd))
        log.flush()
        r = subprocess.run(cmd, cwd=cwd, env=env, stdout=log, stderr=subprocess.STDOUT)
        if r.returncode != 0:
            log.flush()
            tail = open(log_path).read().splitlines()[-15:]
            say("\n".join("      | " + line for line in tail))
            raise Stop("%s failed." % what,
                       "log above (full: %s). Check network and disk space (df -h)." % log_path)

    if not os.path.exists(os.path.join(rust, "cargo", "bin", "cargo")):
        info("Installing Rust (the language the pearl puller is written in)...")
        script = os.path.join(rust, "rustup-init.sh")
        os.makedirs(rust, exist_ok=True)
        try:
            urllib.request.urlretrieve("https://sh.rustup.rs", script)
        except (urllib.error.URLError, OSError) as e:
            raise Stop("downloading Rust failed (%s)." % e,
                       "check network.") from None
        run(["sh", script, "-y", "--no-modify-path", "--profile", "minimal",
             "--default-toolchain", "none"], "installing Rust")
    src = os.path.join(ctx.opt, "src")
    url = "https://github.com/%s.git" % ctx.repo
    if os.path.isdir(os.path.join(src, ".git")):
        info("Getting the newest source code...")
        run(["git", "fetch", "--depth", "1", url, ref], "downloading the source code", src)
        run(["git", "reset", "--hard", "FETCH_HEAD"], "updating the source code", src)
    else:
        info("Downloading the source code...")
        run(["git", "clone", "--depth", "1", "--branch", ref, url, src],
            "downloading the source code")
    swap = os.path.join(ctx.opt, "build.swap")
    if os.path.exists(swap):  # left over from a build that was cut off
        subprocess.run(["swapoff", swap], stdout=log, stderr=log)
        os.unlink(swap)
    mem = meminfo()
    total = mem.get("MemTotal", 0) + mem.get("SwapTotal", 0)
    swap = None
    if total and total < 4096:
        note("This server has little memory (%d MB); building may run out of it." % total)
        if ask_yes(ctx, "Add 4 GB of temporary swap space for the build (removed after)?"):
            swap = os.path.join(ctx.opt, "build.swap")
            for cmd in (["fallocate", "-l", "4G", swap], ["chmod", "600", swap],
                        ["mkswap", swap], ["swapon", swap]):
                if subprocess.run(cmd, stdout=log, stderr=log).returncode != 0:
                    note("Couldn't add swap space; trying without it.")
                    swap = None
                    break
    jobs = max(1, min(os.cpu_count() or 1, (mem.get("MemTotal", 2048) + 1023) // 2048))
    env.update(CARGO_TARGET_DIR=os.path.join(ctx.opt, "build"),
               CARGO_PROFILE_RELEASE_DEBUG="0", CARGO_PROFILE_RELEASE_STRIP="true")
    info("Building the pearl puller. This takes 10 to 40 minutes on a small server;")
    info("you can watch it with: tail -f %s" % log_path)
    try:
        run(["cargo", "build", "--release", "-j", str(jobs), "-p", "azalea",
             "--example", "pearl_puller"], "building the pearl puller", src)
    finally:
        if swap:
            subprocess.run(["swapoff", swap], stdout=log, stderr=log)
            os.unlink(swap)
    return os.path.join(ctx.opt, "build", "release", "examples", "pearl_puller")


def file_sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def git_head(ctx):
    """The commit the source branch is at now, or None."""
    out = ctx.look(["git", "ls-remote", "https://github.com/%s.git" % ctx.repo, ctx.ref]) \
        if ctx.network else None
    return out.split()[0] if out and out.split() else None


def newest_program(ctx, args):
    """(version, how) of the newest program available: a release tag, a
    source commit, or a local file. None if it can't be told (no network)."""
    if args.binary:
        return "file:" + file_sha(args.binary)[:16], "local"
    ch = channel(ctx, args)
    if ch is None:
        return None
    if ch[0] == "release":
        return ch[1], "release"
    head = git_head(ctx)
    return ("git:" + head[:12], "source") if head else None


def ensure_program(ctx, args):
    """Put the pearl puller program in /opt/dripleaf/bin. True if it changed.
    Without --update an installed program is kept; with it, it's replaced
    only by a newer one."""
    target = binary(ctx)
    have = os.path.exists(target)
    if have and not args.update and not args.binary:
        good("The pearl puller program is installed (%s)." % ctx.state.get("program", "?"))
        return False
    newest = newest_program(ctx, args)
    if not have and not newest and ctx.network:
        raise Stop("GitHub release lookup failed.",
                   "check: curl -I https://api.github.com. Retry in a few minutes.")
    if have and not newest:
        note("I couldn't check for a newer program (no answer from GitHub); "
             "keeping this one.")
        return False
    if have and newest[0] == ctx.state.get("version"):
        good("The pearl puller program is the newest (%s)." % newest[0])
        return False
    step("Installing the pearl puller program" if not have else
         "Updating the pearl puller program (%s to %s)"
         % (ctx.state.get("version", "?"), newest[0]))
    if ctx.dry:
        info("(dry run) would %s" % ("copy " + args.binary if args.binary else
                                      "download it, or build it if there's no download"))
        return False
    os.makedirs(os.path.dirname(target), exist_ok=True)
    source, label, version, tmp = None, None, None, None
    tag = newest[0] if newest and newest[1] == "release" else None
    if args.binary:
        source, label = os.path.abspath(args.binary), "local file"
        version = "file:" + file_sha(source)[:16]
    elif tag:
        info("Downloading the ready-made program %s for %s..." % (tag, arch()))
        try:
            source = download_release(ctx, tag)
        except NoAnswer as e:
            if have:  # try again next time rather than build for an hour
                note("Downloading %s didn't work (%s); keeping this program." % (tag, e))
                return False
            note("Downloading %s didn't work (%s)." % (tag, e))
        tmp = os.path.dirname(source) if source else None
        problem = program_runs(source) if source else None
        if problem:
            note("The ready-made program doesn't run on this Linux (%s)." % problem)
            source = None
        if source:
            label, version = "release %s" % tag, tag
        else:
            info("There's no ready-made program for this server; building %s here instead."
                 % tag)
    if not source:
        if ctx.test:
            raise Stop("test mode can't build the program.",
                       "pass --binary PATH with a built pearl_puller.")
        ref = tag or ctx.ref
        source, label = build_from_source(ctx, ref), "built from %s@%s" % (ctx.repo, ref)
        if tag:  # the release's own source, so the next update sees it as current
            version = tag
        else:
            head = ctx.look(["git", "-C", os.path.join(ctx.opt, "src"), "rev-parse", "HEAD"])
            version = "git:" + head.strip()[:12] if head else None
    try:
        problem = None if ctx.test else program_runs(source)
        if problem:
            raise Stop("the pearl puller program %s doesn't run here (%s)." % (source, problem),
                       "run sudo dripleaf-setup --update --from-source to build it on this "
                       "server.")
        if have and version and version == ctx.state.get("version"):
            good("The pearl puller program is the newest (%s)." % version)
            return False
        shutil.copyfile(source, target + ".new")
        os.chmod(target + ".new", 0o755)
        os.replace(target + ".new", target)
    finally:
        if tmp:
            shutil.rmtree(tmp, ignore_errors=True)
    ctx.program_changed = True
    ctx.state["program"] = label
    ctx.state["version"] = version
    ctx.save_state()
    good("Installed the pearl puller program (%s)." % label)
    return True


# ------------------------------------------------------------------ updates

TOOLS = ("dripleaf_setup.py", "dripleaf_tui.py", "dripleaf_hub.py")
# not in older releases: missing is fine
OPTIONAL_TOOLS = ("dripleaf_hub.py",)


def tools_url(ctx, ref, name):
    base = os.environ.get("DRIPLEAF_RAW") or \
        "https://raw.githubusercontent.com/%s/%s/azalea/examples/pearl_puller/vps" % (
            ctx.repo, ref)
    return base.rstrip("/") + "/" + name


def fetch_tools(ctx, args):
    """The newest dripleaf_setup.py and dripleaf_tui.py, from the same
    release as the program (so the setup never writes config the program
    doesn't know): {name: bytes}, only those that differ from the installed
    ones. None if they can't be got."""
    if not ctx.network and not os.environ.get("DRIPLEAF_RAW"):
        return None
    ch = channel(ctx, args)
    if ch is None and not os.environ.get("DRIPLEAF_RAW"):
        return None
    ref = ch[1] if ch else ctx.ref
    out = {}
    for name in TOOLS:
        try:
            req = urllib.request.Request(tools_url(ctx, ref, name),
                                         headers={"User-Agent": "dripleaf-setup"})
            with urllib.request.urlopen(req, timeout=30) as r:
                data = r.read()
            compile(data, name, "exec")  # a cut-off or broken download is never installed
        except urllib.error.HTTPError as e:
            if e.code == 404 and name in OPTIONAL_TOOLS:
                continue
            return None
        except (urllib.error.URLError, OSError, ValueError, SyntaxError):
            return None
        try:
            with open(os.path.join(ctx.opt, "bin", name), "rb") as f:
                same = f.read() == data
        except OSError:
            same = False
        if not same:
            out[name] = data
    return out


def update_tools(ctx, args):
    """Replace the setup and the admin screen with their newest versions.
    True if the setup program itself changed (the caller runs it again)."""
    new = fetch_tools(ctx, args)
    if new is None:
        note("Tools: download failed, kept current.")
        return False
    if not new:
        good("Tools: up to date.")
        return False
    if ctx.dry:
        info("(dry run) would update %s" % ", ".join(sorted(new)))
        return False
    for name, data in new.items():
        path = os.path.join(ctx.opt, "bin", name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path + ".new", "wb") as f:
            f.write(data)
        os.chmod(path + ".new", 0o755)
        os.replace(path + ".new", path)
    good("Updated %s." % ", ".join(sorted(new)))
    if "dripleaf_hub.py" in new:
        systemctl(ctx, "try-restart", "dripleaf-hub")
    return "dripleaf_setup.py" in new


def bot_status(ctx, name):
    """The bot's admin GET /status, or None (stopped, no API, no admin)."""
    import base64
    api = (load_json(os.path.join(ctx.bot_dir(name), "config.json"), {}) or {}).get("api") or {}
    if not api.get("enabled") or not api.get("bind") or not api.get("admin_password"):
        return None
    token = base64.b64encode(("admin:" + api["admin_password"]).encode()).decode()
    try:
        req = urllib.request.Request("http://%s/status" % api["bind"],
                                     headers={"Authorization": "Basic " + token})
        with urllib.request.urlopen(req, timeout=5) as r:
            st = json.loads(r.read().decode())
    except (urllib.error.URLError, OSError, ValueError):
        return None
    return st if isinstance(st, dict) else None


def busy_reason(st):
    """Why the bot shouldn't restart right now, or None."""
    if not st:
        return None  # can't be asked: a restart harms nothing it could tell
    if st.get("busy") or st.get("running"):
        return "it's pulling"
    if st.get("queue_len"):
        return "players are waiting for a pull"
    if st.get("attached"):
        return "someone is attached"
    return None


def runs_old_program(ctx, name):
    """The bot's process runs another file than the installed program (the
    program was replaced since it started): it restarts to use the new one."""
    if ctx.test:
        return getattr(ctx, "program_changed", False) or \
            name in ctx.state.get("restart_pending", [])
    pid = (ctx.look(["systemctl", "show", "-p", "MainPID", "--value",
                     "dripleaf-%s" % name]) or "0").strip()
    if not pid.isdigit() or pid == "0":
        return False
    try:
        if os.readlink("/proc/%s/exe" % pid).endswith(" (deleted)"):
            return True
        running, installed = os.stat("/proc/%s/exe" % pid), os.stat(binary(ctx))
        return (running.st_ino, running.st_dev) != (installed.st_ino, installed.st_dev)
    except OSError:
        return False


def restart_when_idle(ctx, names, wait_s=600):
    """Restart each bot on the new program once it isn't busy, waiting up
    to `wait_s`. A bot that waited in the server's queue to get in (2b2t
    without priority) would wait again, so it's only restarted when asked
    (never by the automatic update). Returns the bots left running the old
    program."""
    pending, held = list(names), []
    deadline = time.time() + wait_s
    while pending:
        for n in list(pending):
            st = bot_status(ctx, n) or {}
            if st.get("server_queue") or st.get("queue_server"):
                pending.remove(n)  # a queue can take hours: not waited for
                held.append(n)
                continue
            if busy_reason(st):
                continue
            pending.remove(n)
            systemctl(ctx, "restart", "dripleaf-%s" % n)
            good("Restarted %s." % n)
        if not pending or time.time() > deadline or ctx.dry or ctx.test:
            break
        info("Waiting: %s (%s)..." % (", ".join(pending), "; ".join(
            "%s: %s" % (n, busy_reason(bot_status(ctx, n)) or "ready") for n in pending)))
        time.sleep(15)
    if held and not ctx.auto:
        note("%s queued to get in: a restart puts them at the back of the queue."
             % ", ".join(held))
        if ask_yes(ctx, "Restart %s anyway?" % ", ".join(held), default=False):
            for n in held:
                systemctl(ctx, "restart", "dripleaf-%s" % n)
                good("Restarted %s." % n)
            held = []
    left = pending + held
    ctx.state["restart_pending"] = left
    ctx.save_state()
    if left:
        note("Still on old program: %s. Restart with r in sudo dripleaf when it suits "
             "(auto-update never restarts queued bots)." % ", ".join(left))
    return left


def update(ctx, args):
    """--update: the newest tools and program, then the bots restarted on it.
    With --auto (the daily timer) nothing is asked and bots are only
    restarted while they aren't pulling."""
    step("Update")
    ch = channel(ctx, args)
    info("From %s, %s" % (ctx.repo, "no answer from GitHub" if ch is None and ctx.network
                          else "offline (--no-network)" if ch is None else
                          "release %s" % ch[1] if ch[0] == "release" else "branch %s" % ch[1]))
    if not args.tools_updated and update_tools(ctx, args):
        info("Restarting setup (new version)...")
        new = os.path.join(ctx.opt, "bin", "dripleaf_setup.py")
        argv = [a for a in (args.argv or []) if a != "--tools-updated"]
        os.execv(sys.executable, [sys.executable, new] + argv + ["--tools-updated"])
    ensure_user(ctx)
    ensure_program(ctx, args)
    install_tools(ctx)
    pending = [n for n in sorted(ctx.state["bots"]) if runs_old_program(ctx, n)]
    if pending:
        if ctx.auto or ask_yes(ctx, "Restart %s for new program? (waits until idle)"
                                    % ", ".join(pending)):
            restart_when_idle(ctx, pending)
        else:
            info("New program used after next restart.")
    ctx.state["last_update"] = int(time.time())
    ctx.save_state()


def set_auto_update(ctx, on):
    """A daily systemd timer that runs dripleaf-setup --update --auto."""
    unit = ctx.p("/etc/systemd/system/dripleaf-update")
    if on:
        if not ctx.dry:
            write_text(unit + ".service", (
                "[Unit]\nDescription=Dripleaf update (tools and pearl puller program)\n"
                "Wants=network-online.target\nAfter=network-online.target\n\n"
                "[Service]\nType=oneshot\n"
                "ExecStart=%s %s/bin/dripleaf_setup.py --update --auto\n"
                "Nice=10\nIOSchedulingClass=idle\nTimeoutStartSec=3h\n"
                % (sys.executable if not ctx.test else "/usr/bin/python3", "/opt/dripleaf")))
            write_text(unit + ".timer", (
                "[Unit]\nDescription=Daily Dripleaf update\n\n"
                "[Timer]\nOnCalendar=daily\nRandomizedDelaySec=2h\nPersistent=true\n\n"
                "[Install]\nWantedBy=timers.target\n"))
        systemctl(ctx, "daemon-reload")
        systemctl(ctx, "enable", "--now", "dripleaf-update.timer")
        good("Auto-update on: daily, bots restart only when idle.")
        info("Log: journalctl -u dripleaf-update")
    else:
        systemctl(ctx, "disable", "--now", "dripleaf-update.timer")
        good("Auto-update off. Manual: sudo dripleaf-setup --update")
    ctx.state["auto_update"] = bool(on)
    ctx.save_state()


def check_update(ctx, args):
    """--check-update: one JSON line for the admin screen, nothing changed."""
    tools = fetch_tools(ctx, args)
    newest = newest_program(ctx, args)
    print(json.dumps({
        "tools": sorted(tools) if tools else [],
        "program": bool(newest and newest[0] != ctx.state.get("version")),
        "version": ctx.state.get("version"),
        "newest": newest[0] if newest else None,
        "auto_update": bool(ctx.state.get("auto_update")),
        "restart_pending": [n for n in sorted(ctx.state["bots"]) if runs_old_program(ctx, n)],
        "checked": tools is not None or newest is not None,
    }))


def install_tools(ctx):
    """dripleaf (the admin screen) and dripleaf-setup on the PATH."""
    here = os.path.dirname(os.path.abspath(__file__))
    bindir = os.path.join(ctx.opt, "bin")
    if ctx.dry:
        return
    os.makedirs(bindir, exist_ok=True)
    for f in TOOLS:
        src, dst = os.path.join(here, f), os.path.join(bindir, f)
        if os.path.exists(src) and os.path.realpath(src) != os.path.realpath(dst):
            shutil.copyfile(src, dst + ".new")
            os.chmod(dst + ".new", 0o755)
            os.replace(dst + ".new", dst)
    links = ctx.p("/usr/local/bin")
    os.makedirs(links, exist_ok=True)
    for name, f in (("dripleaf", "dripleaf_tui.py"), ("dripleaf-setup", "dripleaf_setup.py")):
        link = os.path.join(links, name)
        target = os.path.join("/opt/dripleaf/bin", f) if not ctx.test else os.path.join(bindir, f)
        if os.path.islink(link) or not os.path.exists(link):
            if os.path.islink(link):
                os.unlink(link)
            os.symlink(target, link)


def ensure_user(ctx):
    if ctx.test or ctx.dry:
        ctx.change(["useradd", "--system", "dripleaf"])
        return
    try:
        import pwd
        pwd.getpwnam("dripleaf")
        return
    except KeyError:
        pass
    nologin = shutil.which("nologin") or "/usr/sbin/nologin"
    if shutil.which("useradd"):
        cmd = ["useradd", "--system", "--user-group", "--home-dir", "/opt/dripleaf",
               "--no-create-home", "--shell", nologin, "dripleaf"]
    else:
        subprocess.run(["addgroup", "-S", "dripleaf"])
        cmd = ["adduser", "-S", "-D", "-H", "-h", "/opt/dripleaf", "-s", nologin,
               "-G", "dripleaf", "dripleaf"]
    if subprocess.run(cmd).returncode != 0:
        raise Stop("I couldn't make the system user 'dripleaf' the bots run as.",
                   "run: useradd --system dripleaf")


def own(ctx, path):
    if ctx.dry or ctx.test:
        return
    subprocess.run(["chown", "-R", "dripleaf:dripleaf", path])


def systemctl(ctx, *args):
    return ctx.change(["systemctl"] + list(args), stdout=subprocess.DEVNULL,
                      stderr=subprocess.PIPE, universal_newlines=True)


def service_active(ctx, name):
    return (ctx.look(["systemctl", "is-active", "dripleaf-%s" % name]) or "").strip() == "active"


# ------------------------------------------------------------------ steps


def back_up(ctx, z, name):
    """Copy ZenithProxy's settings (not its program, logs or replays) to
    /opt/dripleaf/backups. Done once per install; the original stays."""
    rec = ctx.state["zenith"].setdefault(z["folder"], {})
    if rec.get("backup") and os.path.exists(os.path.join(rec["backup"], ".complete")):
        good("Backup exists: %s" % rec["backup"])
        return
    dest = os.path.join(ctx.opt, "backups", "zenith-%s-%s" % (name, time.strftime("%Y%m%d-%H%M%S")))
    if ctx.dry:
        info("(dry run) would copy ZenithProxy's settings from %s to %s" % (z["folder"], dest))
        return
    # only ZenithProxy's settings: its top-level files and its plugins folder
    # (the folder may also hold other things, like a home folder would)
    skip = {"launch", "launcher-py.zip", ".lock"}
    limit = 20 * 1024 * 1024
    os.makedirs(dest, mode=0o700, exist_ok=True)
    try:
        for entry in sorted(os.listdir(z["folder"])):
            src = os.path.join(z["folder"], entry)
            if entry in skip or os.path.islink(src):
                continue
            if os.path.isfile(src) and os.path.getsize(src) <= limit:
                shutil.copy2(src, os.path.join(dest, entry))
            elif entry == "plugins" and os.path.isdir(src):
                shutil.copytree(src, os.path.join(dest, entry), symlinks=True,
                                dirs_exist_ok=True)
    except (OSError, shutil.Error) as e:
        raise Stop("I couldn't back up ZenithProxy's settings in %s (%s)." % (z["folder"], e),
                   "check disk space (df -h).") from None
    write_text(os.path.join(dest, "FROM.txt"),
               "Copied from %s on %s.\nThe original folder was not changed.\n"
               % (z["folder"], time.ctime()))
    os.chmod(dest, 0o700)
    open(os.path.join(dest, ".complete"), "w").close()
    rec["backup"] = dest
    ctx.save_state()
    good("Backup: %s" % dest)


def signal_all(ctx, procs, sig):
    for p in procs:
        if ctx.dry or ctx.test:
            ctx.change(["kill", "-" + signal.Signals(sig).name[3:], str(p["pid"])])
            continue
        try:
            os.kill(p["pid"], sig)
        except (ProcessLookupError, PermissionError):
            pass  # already gone


def stop_zenith(ctx, z, name, docker):
    """Stop the ZenithProxy and keep it from starting again by itself.
    Nothing is deleted; every file we edit is backed up first."""
    rec = ctx.state["zenith"].setdefault(z["folder"], {})
    folder = z["folder"]
    backup = rec.get("backup") or os.path.join(ctx.opt, "backups")
    if docker:
        c = docker["container"]
        ctx.change(["docker", "update", "--restart=no", c], stdout=subprocess.DEVNULL)
        if docker["running"]:
            info("Stopping container %s..." % c)
            ctx.change(["docker", "stop", "-t", "30", c], stdout=subprocess.DEVNULL)
    kept, done = set(), set()
    found = unit_files_for(ctx, folder)  # they name the folder: trusted, wherever they are
    for unit in found:
        for u in template_instances(ctx, unit) if unit.endswith("@.service") else [unit]:
            if shared_unit(u):
                kept.add(u)
                continue
            info("Disabling service %s..." % u)
            systemctl(ctx, "disable", "--now", u)
            done.add(u)
    for path, line in cron_lines_for(ctx, folder):
        info("Disabling autostart in %s: %s" % (path, line.strip()))
        if ctx.dry:
            continue
        saved = os.path.join(backup, "cron-" + ctx.real(path).strip("/").replace("/", "_"))
        if not os.path.exists(saved):
            shutil.copy2(path, saved)
        # only the live line itself, not a commented copy of it
        text = "".join("# turned off by dripleaf-setup: " + ln if ln.rstrip("\r\n") == line
                       else ln for ln in open(path).read().splitlines(True))
        if ctx.test or not inside(path, "/var/spool/cron"):
            write_text(path, text, mode=os.stat(path).st_mode & 0o777)
        else:
            user = os.path.basename(path)
            r = subprocess.run(["crontab", "-u", user, "-"], input=text,
                               universal_newlines=True, stderr=subprocess.PIPE)
            if r.returncode != 0:
                raise Stop("I couldn't turn off ZenithProxy's autostart in %s's crontab (%s)."
                           % (user, (r.stderr or "").strip() or "crontab failed"),
                           "comment out this line with: sudo crontab -u %s -e\n  %s"
                           % (user, line.strip()))
    procs = all_procs()
    mine = zenith_procs(folder, procs, ctx.self_pids)
    managers = {manager_of(p, procs) for p in mine}
    # a service that runs it through a script of its own (not found above)
    for kind, unit in sorted(managers):
        if kind != "systemd" or unit in done:
            continue
        if not shared_unit(unit) and unit_file_name(unit) in found or \
                only_this_zenith(ctx, unit, procs, mine) and \
                confirm_unit_off(ctx, unit, folder):
            info("Disabling service %s (runs this ZenithProxy)..." % unit)
            systemctl(ctx, "disable", "--now", unit)
        else:
            kept.add(unit)
    for unit in sorted(kept):
        if shared_unit(unit):
            note("ZenithProxy was started from cron or a script (its autostart line is "
                 "handled separately); not turning off %s." % unit)
        else:
            note("Service %s stays on; only ZenithProxy is stopped. Take ZenithProxy out of "
                 "it, or it may start again at the next reboot and fight the bot for the "
                 "account." % unit)
    for user in sorted({u for kind, u in managers if kind == "pm2"}):
        # pm2 would start it again: stop it in pm2 (as the user who runs pm2) and save
        note("%s runs under pm2: stopping it there too." % folder)
        as_user = [] if user in ("", "root") else ["runuser", "-u", user, "--"]
        try:
            apps = json.loads(ctx.look(as_user + ["pm2", "jlist"]) or "[]")
        except ValueError:
            apps = []
        for app in apps:
            if inside(app.get("pm2_env", {}).get("pm_cwd", ""), folder):
                ctx.change(as_user + ["pm2", "stop", str(app["name"])],
                           stdout=subprocess.DEVNULL)
                ctx.change(as_user + ["pm2", "save"], stdout=subprocess.DEVNULL)
    if mine:
        info("Stopping ZenithProxy (%s)..." % ", ".join(
            "%s %d" % (p["comm"], p["pid"]) for p in mine))
        signal_all(ctx, mine, signal.SIGTERM)
    if not ctx.dry and not ctx.test:
        def running():
            return zenith_procs(folder, all_procs(), ctx.self_pids)
        for _ in range(60):
            if not running():
                break
            time.sleep(0.5)
        signal_all(ctx, running(), signal.SIGKILL)
        # something (a loop script, a service, pm2) may start it again: watch a while
        if mine:
            info("Checking it stays stopped (15 s)...")
            for _ in range(15):
                time.sleep(1)
                if running():
                    break
        left = running()
        if left:
            how = sorted({manager_of(p, all_procs())[0] for p in left})
            raise Stop("ZenithProxy in %s keeps running (started again by: %s)."
                       % (folder, ", ".join(how)),
                       "stop it yourself (tmux/screen window, service, or restart script).")
    rec["stopped"] = True
    ctx.save_state()
    good("ZenithProxy %s stopped (files untouched)." % folder)


def bot_file(ctx, name, cfg, key, default):
    """A file the bot's config names (auth_cache, chambers_file). The bot's
    user can edit that config, so only a plain file name in its folder."""
    value = cfg.get(key) or default
    if not isinstance(value, str) or value == "." or "/" in value or ".." in value:
        note("The bot '%s' has an odd %s in its config.json; using %s." % (name, key, default))
        value = default
    return os.path.join(ctx.bot_dir(name), value)


def auth_cache(ctx, name, cfg):
    """The bot's sign-in file."""
    return bot_file(ctx, name, cfg, "auth_cache", "azalea-auth.json")


def ms_login(ctx, name, expect=None):
    """Sign a bot in to Microsoft: show the link and code, wait for it."""
    folder = ctx.bot_dir(name)
    cfg = load_json(os.path.join(folder, "config.json"), {}) or {}
    cache = auth_cache(ctx, name, cfg)
    if ctx.dry or ctx.test:
        info("(%s) would ask you to sign in to Microsoft for %s"
             % ("dry run" if ctx.dry else "test mode", name))
        return
    while True:
        say("")
        say(_c("1", "  Sign in for the bot '%s'%s:" % (
            name, " (ZenithProxy used the account %s)" % expect if expect else "")))
        own(ctx, folder)
        proc = subprocess.Popen(as_bot(ctx, [binary(ctx), "config.json", "--login"]), cwd=folder,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                universal_newlines=True, bufsize=1)
        account = None
        too_many = False
        for raw in proc.stdout:
            line = re.sub(r"\x1b\[[0-9;]*m", "", raw).strip()
            too_many = too_many or "HTTP 429" in line
            m = re.search(r"Go to (\S+)", line)
            if m:
                say("    1. Open this link on any device:")
                say("         " + _c("1;4", m.group(1)))
                say("    2. Sign in with the Microsoft account that owns the bot's Minecraft.")
                say("    Waiting (link valid ~15 min)...")
                continue
            m = re.match(r"logged in as (\S+)", line)
            if m:
                account = m.group(1)
            elif line:
                info(line)
        proc.wait()
        own(ctx, folder)
        if proc.returncode == 0 and account:
            if expect and expect != "Unknown" and account.lower() != expect.lower():
                note("You signed in as %s, but ZenithProxy used %s." % (account, expect))
                if not ask_yes(ctx, "Use %s for this bot anyway?" % account, default=False):
                    os.unlink(cache)
                    continue
            good("Signed in as %s." % account)
            return account
        if too_many:
            # Minecraft limits sign-ins per server address: another try now
            # only keeps the limit going
            if is_placeholder(cache):
                os.unlink(cache)
            raise Stop("Minecraft says too many sign-ins from this server right now.",
                       "wait about an hour, then run: sudo dripleaf-setup "
                       "(ZenithProxy keeps running meanwhile).")
        if is_placeholder(cache):
            # ZenithProxy's sign-in was renewed but Xbox or Minecraft said no:
            # drop the copy, so the next try shows a link
            os.unlink(cache)
            note("ZenithProxy's sign-in didn't work for the bot; sign in with a link instead.")
            continue
        if not ask_yes(ctx, "Signing in didn't work. Try again?"):
            raise Stop("the bot '%s' isn't signed in." % name,
                       "run sudo dripleaf-setup --login %s when you're ready." % name)


JAVA_CLIENT_ID = "00000000402b5328"  # the Minecraft launcher's; ZenithProxy's default
MSA_SCOPE = "service::user.auth.xboxlive.com::MBI_SSL"


def zenith_login(folder):
    """ZenithProxy's sign-in from its mc_auth_cache.json, when it's a
    Minecraft-launcher one the bot can renew: its Microsoft refresh key, and
    its Minecraft login and profile when those are still good. Else None."""
    cache = load_json(os.path.join(folder, "mc_auth_cache.json"))
    if not isinstance(cache, dict):
        return None
    app = cache.get("msaApplicationConfig")
    tok = cache.get("msaToken")
    if not isinstance(app, dict) or not isinstance(tok, dict):
        return None
    if app.get("clientId") != JAVA_CLIENT_ID or app.get("environment", "LIVE") != "LIVE":
        return None
    refresh = tok.get("refreshToken")
    if not isinstance(refresh, str) or not refresh:
        return None
    out = {"refresh": refresh}
    mc = cache.get("minecraftToken")
    prof = cache.get("minecraftProfile")
    if isinstance(mc, dict) and isinstance(prof, dict):
        token, ends = mc.get("token"), mc.get("expireTimeMs")
        pid, pname = prof.get("id"), prof.get("name")
        # used only with 10+ minutes left, and given up 5 minutes early
        if (isinstance(token, str) and token and isinstance(ends, (int, float))
                and ends / 1000 - time.time() > 600
                and isinstance(pid, str) and isinstance(pname, str) and pname):
            out.update(mc_token=token, mc_ends=int(ends / 1000) - 300,
                       profile_id=pid, profile_name=pname)
    return out


def placeholder_login(account, z):
    """An azalea-auth.json entry from ZenithProxy's sign-in (zenith_login).
    With ZenithProxy's Minecraft login the bot starts on it as is (no
    Minecraft sign-in until it runs out, so no rate limit now); without it,
    everything but the refresh key is expired and the bot renews it."""
    mc = "mc_token" in z
    return [{
        "cache_key": account,
        "client_id": JAVA_CLIENT_ID,
        "msa": {"expires_at": 0, "data": {
            "token_type": "bearer", "expires_in": 0, "scope": MSA_SCOPE,
            "access_token": "", "refresh_token": z["refresh"], "user_id": ""}},
        "xbl": {"expires_at": 0, "data": {"token": "", "user_hash": ""}},
        "mca": {"expires_at": z["mc_ends"] if mc else 0, "data": {
            "username": "", "roles": [], "access_token": z["mc_token"] if mc else "",
            "token_type": "Bearer", "expires_in": 0}},
        "profile": {"id": z["profile_id"] if mc else "00000000-0000-0000-0000-000000000000",
                    "name": z["profile_name"] if mc else "", "skins": [], "capes": []},
    }]


def is_placeholder(path):
    cache = load_json(path)
    return isinstance(cache, list) and any(
        isinstance(e, dict) and isinstance(e.get("profile"), dict)
        and not e["profile"].get("name") for e in cache)


def sign_in_from_zenith(ctx, z, name, cfg, expect):
    """Sign the bot in with ZenithProxy's own sign-in (copied, never shown):
    no link to open. Falls back to the link when it can't be used. Renewing
    may replace ZenithProxy's saved key at Microsoft: going back to
    ZenithProxy later can need a new ZenithProxy sign-in."""
    if ctx.dry or ctx.test or cfg.get("auth") != "microsoft":
        return ms_login(ctx, name, expect)
    zl = zenith_login(z["folder"])
    path = auth_cache(ctx, name, cfg)
    if zl and not os.path.exists(path):
        info("Using ZenithProxy's sign-in (falls back to a link if it doesn't work).")
        write_json(path, placeholder_login(cfg.get("account"), zl), mode=0o600)
        own(ctx, path)
    try:
        return ms_login(ctx, name, expect)
    finally:
        # never leave the copy behind unused: logged_in() would trust it
        if is_placeholder(path):
            os.unlink(path)


def logged_in(ctx, name, cfg):
    if cfg.get("auth") != "microsoft":
        return True
    cache = load_json(auth_cache(ctx, name, cfg))
    return isinstance(cache, list) and any(
        isinstance(e, dict) and e.get("cache_key") == cfg.get("account") for e in cache)


def write_bot(ctx, name, plan, chambers, taken):
    """The bot's folder, config and chambers. An existing config is kept
    (it may have been edited); imported chambers are only added."""
    folder = ctx.bot_dir(name)
    cfg_path = os.path.join(folder, "config.json")
    cfg = load_json(cfg_path)
    added = 0
    if cfg is None and os.path.exists(cfg_path):
        raise Stop("the settings of %s (%s) can't be read; they may have a typo."
                   % (name, cfg_path),
                   "fix it (e in sudo dripleaf) or move it away.")
    if cfg is not None:
        good("Config exists, kept: %s (%s)." % (name, cfg_path))
        if plan.get("attach") and "attach" not in cfg and not ctx.dry:
            cfg["attach"] = attach_config(plan["attach"]["port"], plan["attach"]["allow"])
            write_json(cfg_path, cfg, mode=0o600)
            good("Pass-through added to it (port %d)." % plan["attach"]["port"])
    else:
        cfg = make_config(plan, next_port(ctx, taken))
        if ctx.dry:
            info("(dry run) would write %s:" % cfg_path)
            for line in json.dumps(masked(cfg), indent=2).splitlines():
                info("  " + line)
        else:
            write_json(cfg_path, cfg, mode=0o600)
            good("Config written: %s." % name)
    if chambers:
        path = bot_file(ctx, name, cfg, "chambers_file", "chambers.json")
        have = load_json(path, [])
        if not isinstance(have, list):
            raise Stop("%s is damaged." % path,
                       "move it away (holds saved chambers).")
        known = {tuple(c.get("trapdoor", [])) for c in have}
        new = [c for c in chambers if tuple(c["trapdoor"]) not in known]
        if new:
            if ctx.dry:
                info("(dry run) would add %d imported chambers to %s" % (len(new), path))
            else:
                write_json(path, have + new, mode=0o600)
                good("Imported %d pearl%s from ZenithProxy."
                     % (len(new), "" if len(new) == 1 else "s"))
            added = len(new)
    if not ctx.dry:
        own(ctx, folder)
        os.chmod(folder, 0o750)
        check_config(ctx, folder)
    return cfg, added


def start_bot(ctx, name):
    unit = ctx.p("/etc/systemd/system/dripleaf-%s.service" % name)
    if ctx.dry:
        info("(dry run) would write %s and start it" % unit)
        return
    write_text(unit, unit_text(ctx, name))
    systemctl(ctx, "daemon-reload")
    r = systemctl(ctx, "enable", "--now", "dripleaf-%s" % name)
    if r is not None and r.returncode != 0:
        raise Stop("the bot '%s' didn't start: %s" % (name, (r.stderr or "").strip()),
                   "look at its log with: journalctl -u dripleaf-%s -n 50" % name)
    good("Service dripleaf-%s started, enabled at boot." % name)


def wait_online(ctx, name, cfg, seconds=45):
    """True once the bot is on the server, False if not in time, None if it
    can't be asked (no admin API, or a dry or test run)."""
    if ctx.dry or ctx.test:
        return None
    import base64
    api = cfg.get("api") or {}
    bind, password = api.get("bind"), api.get("admin_password")
    if not api.get("enabled", True) or not bind or not password:
        info("%s started; check it in sudo dripleaf." % name)
        return None
    token = base64.b64encode(("admin:" + password).encode()).decode()
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            req = urllib.request.Request("http://%s/status" % bind,
                                         headers={"Authorization": "Basic " + token})
            with urllib.request.urlopen(req, timeout=3) as r:
                st = json.loads(r.read().decode())
            if st.get("connected"):
                q = st.get("server_queue") or {}
                good("%s online on %s%s." % (
                    name, cfg["server"], ", in its queue at %s" % q["position"]
                    if q.get("position") else ""))
                return True
        except (urllib.error.URLError, OSError, ValueError):
            pass
        time.sleep(2)
    return False


# what a bot's log says when it can't get on, and what to do about it
LOG_HINTS = [
    (r"failed to lookup|name or service not known|no such host|resolve|dns",
     "host doesn't exist (typo?).", True),
    (r"connection refused", "wrong port, or server down.", True),
    (r"timed out|timeout", "no answer: wrong address or firewall.", True),
    (r"banned", "account banned on this server.", False),
    (r"not white-?listed|whitelist", "bot not on the server's whitelist.", False),
    (r"logged in from another location|duplicate_login",
     "account in use elsewhere (ZenithProxy or a game?).", False),
    (r"invalid session|unauthori[sz]ed|authenticat|\b401\b|token",
     "Microsoft sign-in rejected: sudo dripleaf-setup --login NAME", False),
    (r"outdated|incompatible|version", "server version not supported.", False),
]


def diagnose(ctx, name):
    """The bot's recent log lines that matter, and a hint: (lines, hint,
    address problem)."""
    out = ctx.look(["journalctl", "-u", "dripleaf-%s" % name, "-n", "40", "--no-pager",
                    "-o", "cat"]) or ""
    lines = []
    for x in out.splitlines():
        x = re.sub(r"\x1b\[[0-9;]*m", "", x).strip()
        # "2026-...Z  WARN azalea_client::plugins::join: text" to "WARN text"
        x = re.sub(r"^\S+Z\s+", "", x)
        x = re.sub(r"^(\w+)\s+[\w:]+::\w+:\s*", r"\1 ", x)
        if x and re.search(r"error|warn|fail|disconnect|refused|kick|ban|denied|timed out",
                           x, re.I) and x not in lines:
            lines.append(x)
    text = "\n".join(lines).lower()
    for pattern, hint, address in LOG_HINTS:
        if re.search(pattern, text):
            return lines[-3:], hint.replace("NAME", name), address
    return lines[-3:], None, False


def set_server(ctx, name, server):
    path = os.path.join(ctx.bot_dir(name), "config.json")
    cfg = load_json(path)
    cfg["server"] = server
    write_json(path, cfg, mode=0o600)
    own(ctx, ctx.bot_dir(name))
    return cfg


def bring_online(ctx, name, cfg):
    """Wait for the bot to get on; if it doesn't, say why and offer to fix
    the address (the usual mistake)."""
    while wait_online(ctx, name, cfg) is False:
        lines, hint, address = diagnose(ctx, name)
        note("%s not on %s after 45 s." % (name, cfg["server"]))
        for x in lines:
            info(_c("2", "log: " + x[:95]))
        if hint:
            info("Likely: " + hint)
        if ctx.yes or not ask_yes(ctx, "Change server of %s (now %s)?"
                                       % (name, cfg["server"]), default=address):
            info("It keeps retrying. Check: sudo dripleaf (l log, e config).")
            return
        cfg = set_server(ctx, name, ask_server(ctx, cfg["server"]))
        systemctl(ctx, "restart", "dripleaf-%s" % name)
        info("Restarted %s, checking again..." % name)


# ------------------------------------------------------------------ flows


def plan_zenith(ctx, z, names, prev=None):
    """Ask the questions for one ZenithProxy bot. Returns the plan. With
    `prev` (going through it again) its answers are the suggestions."""
    rec = ctx.state["zenith"].get(z["folder"], {})
    base = z["username"] if z["username"] != "Unknown" else os.path.basename(z["folder"])
    name = slug(base)
    n = 2
    while name in names:
        name, n = "%s-%d" % (slug(base), n), n + 1
    if prev is None:
        say("")
        say(_c("1", "  ZenithProxy in %s" % z["folder"]))
        if z["offline"]:
            info("Account: %s (offline)" % z["username"])
        else:
            info("Account: %s (Microsoft, sign-in link later)" % (
                z["username"] if z["username"] != "Unknown" else "not known yet"))
        info("Server: %s" % z["server"])
    if rec.get("name") and os.path.isdir(ctx.bot_dir(rec["name"])):
        name = rec["name"]  # a run that stopped halfway made its folder already
        info("Name: %s (from earlier run)" % name)
    else:
        name = ask_name(ctx, prev["name"] if prev else rec.get("name") or name, names)
    if z["offline"]:
        account = z["username"]
    else:
        account = z["email"] or (z["username"] if z["username"] != "Unknown" else name)
    homes = [w for w in z["waypoints"] if re.search(r"home|stash|pearl|stasis|base|bot",
                                                    str(w.get("id", "")), re.I)
             and "overworld" in str(w.get("dimension", "overworld")).lower()]
    default = prev["home"] if prev else \
        [homes[0]["x"], homes[0]["y"], homes[0]["z"]] if homes else None
    home = ask_pos(ctx, "Home x y z (Enter = %s):" % ("suggestion" if default else
                                                       "its spot by the chambers"), default)
    whitelist, players = [], []
    if z["whitelist"]:
        shown = ", ".join(e["name"] for e in z["whitelist"][:8])
        more = "" if len(z["whitelist"]) <= 8 else " and %d more" % (len(z["whitelist"]) - 8)
        if ask_yes(ctx, "Whitelist only (%s%s)?"
                        % (shown, more), default=bool(prev["whitelist"]) if prev else True):
            whitelist = sorted({e["uuid"] for e in z["whitelist"]})
            players = [e["name"] for e in z["whitelist"]]
    elif prev is None:
        info("Players: everyone (no whitelist in ZenithProxy).")
    plus = z.get("pearl_plus")
    if plus is not None:
        # Pearl+ players weren't on ZenithProxy's whitelist, and they say
        # "load <base>" in public chat
        if whitelist:
            whitelist = sorted(set(whitelist) | set(plus))
        if prev is None:
            info("Pearl+: its %d player%s can load their own pearls too; 'load <name>' works in "
                 "public chat and whispers, like Pearl+." % (len(plus), "" if len(plus) == 1 else "s"))
    webhooks = list(z["webhooks"])
    if webhooks:
        if prev is None:
            info("Discord: %d webhook(s) found, used." % len(webhooks))
    else:
        hook = ask_hook(ctx, prev["webhooks"][0] if prev and prev["webhooks"] else "")
        webhooks = [hook] if hook else []
    attach = None
    if z.get("proxy_port") and not z["offline"]:
        if z.get("proxy_open") or not z["whitelist"]:
            if prev is None:
                info("Pass-through: off (ZenithProxy let anyone log in as the bot; "
                     "turn it on later in the bot's settings, see README Attach).")
        elif ask_yes(ctx, "Pass-through on port %d (log in as the bot with Minecraft 1.21.4, "
                          "for %s, like ZenithProxy)?" % (
                              z["proxy_port"], ", ".join(e["name"] for e in z["whitelist"][:8])),
                     default=bool(prev.get("attach")) if prev else True):
            attach = {"port": z["proxy_port"],
                      "allow": sorted({e["uuid"] for e in z["whitelist"]}),
                      "names": [e["name"] for e in z["whitelist"]]}
    if prev is None:
        chambers, skipped = import_pearls(ctx, z)
    else:
        chambers, skipped = prev["chambers"], prev["skipped"]
    return {"name": name, "attach": attach, "folder": z["folder"], "offline": z["offline"],
            "account": account,
            "expect": z["username"], "server": z["server"], "home": home,
            "whitelist": whitelist, "players": players, "webhooks": webhooks,
            "public_chat": plus is not None,
            "chambers": chambers, "skipped": skipped}


def offer_attach(ctx, z, bot):
    """Once per moved bot: pass-through from its old ZenithProxy (port and
    whitelist) when the move didn't set it (moves before it was offered)."""
    rec = ctx.state["zenith"].setdefault(z["folder"], {})
    if rec.get("attach_asked") or z["offline"] or not z.get("proxy_port") \
            or z.get("proxy_open") or not z["whitelist"]:
        return
    path = os.path.join(ctx.bot_dir(bot), "config.json")
    cfg = load_json(path)
    if not isinstance(cfg, dict) or "attach" in cfg:
        return
    if ask_yes(ctx, "Turn on pass-through for %s on port %d (log in as the bot with "
                    "Minecraft 1.21.4, for %s, like its ZenithProxy)?" % (
                        bot, z["proxy_port"], ", ".join(e["name"] for e in z["whitelist"][:8]))):
        cfg["attach"] = attach_config(z["proxy_port"], sorted({e["uuid"] for e in z["whitelist"]}))
        if not ctx.dry:
            write_json(path, cfg, mode=0o600)
            own(ctx, path)
        good("Pass-through set for %s; used after its next restart (r in sudo dripleaf; "
             "a bot in the server's queue goes to the back)." % bot)
    rec["attach_asked"] = True
    ctx.save_state()


def offer_pearl_plus(ctx, z, bot):
    """Once per moved bot that had Pearl+: let its players use the bot
    (moves before this was offered let only ZenithProxy's whitelist in, by
    whisper only, so Pearl+ players got no answer). Asked again once for
    bots set before plain public lines (2b2t) were taken."""
    rec = ctx.state["zenith"].setdefault(z["folder"], {})
    plus = z.get("pearl_plus")
    if rec.get("pearl_plus_asked") == 2 or plus is None:
        return
    path = os.path.join(ctx.bot_dir(bot), "config.json")
    cfg = load_json(path)
    if not isinstance(cfg, dict):
        return
    chat = cfg.get("chat") if isinstance(cfg.get("chat"), dict) else {}
    wl = cfg.get("whitelist") if isinstance(cfg.get("whitelist"), list) else []
    missing = [u for u in plus if wl and u not in {str(w).lower() for w in wl}]
    if chat.get("public_commands") and chat.get("public_system_chat") and not missing \
            and "commands" in chat:
        rec["pearl_plus_asked"] = 2
        ctx.save_state()
        return
    again = rec.get("pearl_plus_asked") is True and chat.get("public_commands")
    if again:
        question = ("Also take %s's public chat when the server sends it as plain <Name> "
                    "lines (2b2t does; Pearl+ did)?" % bot)
    else:
        question = ("Let the Pearl+ players of %s use it (%d player%s, 'load <name>' in "
                    "public chat or whispers, like Pearl+)?" % (
                        bot, len(plus), "" if len(plus) == 1 else "s"))
    if ask_yes(ctx, question):
        if again:
            # keep the admin's own chat settings
            chat["public_system_chat"] = True
            chat.setdefault("commands", chat_config(True)["commands"])
        else:
            chat.update(chat_config(True))
        cfg["chat"] = chat
        if wl:
            cfg["whitelist"] = wl + missing
        if not ctx.dry:
            write_json(path, cfg, mode=0o600)
            own(ctx, path)
        good("Pearl+ players set for %s; used after its next restart (r in sudo dripleaf; "
             "a bot in the server's queue goes to the back)." % bot)
    rec["pearl_plus_asked"] = 2
    ctx.save_state()


def convert(ctx, args):
    step("Find ZenithProxy")
    docker = docker_zeniths(ctx)
    folders = outer_dropped(sorted(set(find_zenith_folders(ctx))
                                   | set(shared_dropped(ctx, sorted(docker)))))
    adopt_halfway(ctx, folders)
    procs = all_procs()
    done = {f: r for f, r in ctx.state["zenith"].items() if r.get("bot")}
    if not folders:
        say("")
        info("No ZenithProxy found (/root, /home, /opt, /srv, Docker).")
        info("Other folder: sudo dripleaf-setup --search /path")
        info("New bot:      sudo dripleaf-setup --add")
        return
    todo = []
    for f in folders:
        z = read_zenith_or_skip(f, docker.get(f))
        if z is None:
            continue
        running = zenith_procs(f, procs, ctx.self_pids)
        how = sorted({manager_of(p, procs)[0] for p in running})
        if f in docker:
            how = ["docker"] if docker[f]["running"] else []
        units = unit_files_for(ctx, f)
        state = ("running (%s)" % ", ".join(how)) if how else "not running"
        if units:
            state += "; service %s" % ", ".join(units)
        if f in done:
            bot = done[f]["bot"]
            if how:
                note("%s was moved to the Dripleaf bot '%s', but ZenithProxy is running "
                     "again there." % (f, bot))
                if ask_yes(ctx, "Stop that ZenithProxy again?"):
                    stop_zenith(ctx, z, bot, docker.get(f))
            else:
                good("%s is already the Dripleaf bot '%s'." % (f, bot))
            offer_attach(ctx, z, bot)
            offer_pearl_plus(ctx, z, bot)
            continue
        info("- %s: account %s, server %s, %d saved pearl%s, %s"
             % (f, z["username"], z["server"], len(z["pearls"]),
                "" if len(z["pearls"]) == 1 else "s", state))
        todo.append(z)
    if not todo:
        say("")
        info("Nothing to move. Bots: sudo dripleaf. New bot: sudo dripleaf-setup --add")
        return
    if not ask_yes(ctx, "Move %s to Dripleaf? (ZenithProxy stopped, not deleted)"
                        % ("this bot" if len(todo) == 1 else "these %d bots" % len(todo))):
        if len(todo) > 1 and ask_yes(ctx, "Pick one by one?"):
            todo = [z for z in todo if ask_yes(ctx, "Move %s?" % z["folder"])]
        else:
            todo = []
    if not todo:
        info("Nothing moved.")
        return

    step("Questions per bot (Enter = suggestion)")
    names = set(os.listdir(os.path.join(ctx.opt, "bots"))) \
        if os.path.isdir(os.path.join(ctx.opt, "bots")) else set()
    plans = []
    for z in todo:
        others = names | {p["name"] for _, p in plans}
        plans.append((z, settle(ctx, lambda prev, z=z, o=others: plan_zenith(ctx, z, o, prev))))
    while True:  # one last look at everything before anything changes
        step("Plan: move %d bot%s" % (len(plans), "" if len(plans) == 1 else "s"))
        for _, p in plans:
            info("%-14s %s on %s  (from %s)" % (p["name"], p["account"], p["server"],
                                                p["folder"]))
        info("Each: back up ZenithProxy config, write bot config, stop ZenithProxy (not deleted),")
        info("start bot.")
        if ask_yes(ctx, "Go ahead?"):
            break
        raw = ask(ctx, "Bot to change or leave out (Enter = quit, nothing changed):", "").strip()
        if not raw:
            info("Nothing changed.")
            return
        which = slug(raw)
        hit = [i for i, (_, p) in enumerate(plans) if p["name"] == which]
        if not hit:
            info("No bot %s (have: %s)."
                 % (which, ", ".join(p["name"] for _, p in plans)))
            continue
        i = hit[0]
        if ask_yes(ctx, "Leave %s out of this move? (its ZenithProxy keeps running)" % which,
                   default=False):
            del plans[i]
            if not plans:
                info("Nothing moved.")
                return
            continue
        z, old_plan = plans[i]
        others = names | {p["name"] for j, (_, p) in enumerate(plans) if j != i}
        plan = plan_zenith(ctx, z, others, old_plan)
        plans[i] = (z, settle(ctx, lambda prev, z=z, o=others, first=plan:
                              first if prev is None else plan_zenith(ctx, z, o, prev)))
    for z, plan in plans:
        ctx.state["zenith"].setdefault(z["folder"], {})["name"] = plan["name"]
    ctx.save_state()

    prepare(ctx, args)
    taken = used_ports(ctx)
    for z, plan in plans:
        name = plan["name"]
        step("Move '%s'" % name)
        back_up(ctx, z, name)
        cfg, imported = write_bot(ctx, name, plan, plan["chambers"], taken)
        # sign in before stopping ZenithProxy, so the bot is down only briefly
        if not logged_in(ctx, name, cfg):
            sign_in_from_zenith(ctx, z, name, cfg, plan["expect"])
        stop_zenith(ctx, z, name, docker.get(z["folder"]))
        start_bot(ctx, name)
        ctx.state["zenith"][z["folder"]]["bot"] = name
        ctx.state["bots"][name] = {"from": z["folder"]}
        ctx.save_state()
        bring_online(ctx, name, cfg)
        if imported:
            info("Imported pearls: pullable once the bot sees them. Trapdoor chambers only.")
    left = other_autostarts(ctx, folders)
    if left:
        say("")
        note("Possible ZenithProxy autostart, folder unknown, not changed. Comment out if needed:")
        for path, line in left:
            info("%s: %s" % (ctx.real(path), line.strip()[:100]))
    finish(ctx)


def plan_new(ctx, names, prev=None):
    """The questions for a new bot (prev: going through them again)."""
    p = prev or {}
    default, n = p.get("name") or "pearls", 2
    while default in names:
        default, n = "pearls-%d" % n, n + 1
    name = ask_name(ctx, default, names)
    server = ask_server(ctx, p.get("server", ""))
    offline = not ask_yes(ctx, "Does the bot use a Microsoft (paid Minecraft) account?",
                          default=not p.get("offline", False))
    if offline:
        account = ask(ctx, "The bot's player name:", p.get("account") or name)
        while not MC_NAME.match(account):
            if ctx.yes:
                raise Stop("%s isn't a Minecraft name." % account,
                           "run it again without --yes.")
            info("Player name: letters, numbers, _, max 16.")
            account = ask(ctx, "The bot's player name:", "")
    else:
        account = ask(ctx, "The account's email (only used to tell sign-ins apart):",
                      p.get("account") or name)
    home = ask_pos(ctx, "Home x y z (Enter = its spot by the chambers):", p.get("home"))
    players, whitelist = ask_players(ctx, offline, p.get("players") or ())
    hook = ask_hook(ctx, p["webhooks"][0] if p.get("webhooks") else "")
    return {"name": name, "server": server, "offline": offline, "account": account,
            "home": home, "players": players, "whitelist": whitelist,
            "webhooks": [hook] if hook else []}


def add_bot(ctx, args):
    step("Add bot")
    names = set(os.listdir(os.path.join(ctx.opt, "bots"))) \
        if os.path.isdir(os.path.join(ctx.opt, "bots")) else set()
    plan = settle(ctx, lambda prev: plan_new(ctx, names, prev))
    name = plan["name"]
    prepare(ctx, args)
    cfg, _ = write_bot(ctx, name, plan, [], used_ports(ctx))
    if not logged_in(ctx, name, cfg):
        ms_login(ctx, name)
    start_bot(ctx, name)
    ctx.state["bots"][name] = {"from": None}
    ctx.save_state()
    bring_online(ctx, name, cfg)
    finish(ctx)


def relogin(ctx, name):
    cfg = load_json(os.path.join(ctx.bot_dir(name), "config.json"))
    if cfg is None:
        raise Stop("there's no bot called %s." % name,
                   "see the names with: ls /opt/dripleaf/bots")
    if cfg.get("auth") != "microsoft":
        good("%s is offline: no sign-in." % name)
        return
    was_running = service_active(ctx, name)
    if was_running:
        systemctl(ctx, "stop", "dripleaf-%s" % name)
    cache = auth_cache(ctx, name, cfg)
    moved = os.path.exists(cache) and not ctx.dry
    if moved:
        os.replace(cache, cache + ".old")
    try:
        ms_login(ctx, name)
    except BaseException:
        if moved and not os.path.exists(cache):
            os.replace(cache + ".old", cache)
            info("Kept the old sign-in.")
        raise
    finally:
        if was_running:
            systemctl(ctx, "start", "dripleaf-%s" % name)
    if not was_running and ask_yes(ctx, "Start the bot '%s' now?" % name):
        systemctl(ctx, "start", "dripleaf-%s" % name)


def prepare(ctx, args):
    step("Prepare")
    if not ctx.dry and (args.repo or args.ref):
        ctx.state["repo"], ctx.state["ref"] = ctx.repo, ctx.ref
    ensure_user(ctx)
    if not ctx.dry:
        os.makedirs(os.path.join(ctx.opt, "bots"), exist_ok=True)
        os.makedirs(os.path.join(ctx.opt, "backups"), mode=0o700, exist_ok=True)
    changed = ensure_program(ctx, args)
    install_tools(ctx)
    if changed and ctx.state["bots"]:
        # only the bots already running; a bot being added starts on its own
        running = [n for n in sorted(ctx.state["bots"]) if runs_old_program(ctx, n)]
        if running and ask_yes(ctx, "Restart %s for new program? (waits until idle)"
                                    % ", ".join(running)):
            restart_when_idle(ctx, running)


def verify(ctx):
    """Check every bot is set up right: running, starting at boot, on its
    server, and its old ZenithProxy stopped. True when all are."""
    step("Check")
    if ctx.dry or ctx.test:
        info("(%s) would check each bot" % ("dry run" if ctx.dry else "test mode"))
        return True
    names = sorted(ctx.state["bots"])
    if not names:
        info("No bots. Add: sudo dripleaf-setup --add")
        return True
    procs, bad = all_procs(), 0
    for name in names:
        unit = "dripleaf-%s" % name
        problems, facts = [], []
        if not service_active(ctx, name):
            problems.append("not running (s in sudo dripleaf)")
        if (ctx.look(["systemctl", "is-enabled", unit]) or "").strip() != "enabled":
            problems.append("not enabled at boot (systemctl enable %s)" % unit)
        st = bot_status(ctx, name)
        if st and st.get("connected"):
            q = st.get("server_queue") or {}
            facts.append("online as %s" % st.get("username") if not q else
                         "in the server's queue at %s" % q.get("position"))
            facts.append("%s chamber%s" % (st.get("chambers", 0),
                                           "" if st.get("chambers") == 1 else "s"))
        elif st is not None:
            problems.append("not online (l in sudo dripleaf = log)")
        else:
            facts.append("status unknown (no admin API)")
        folder = (ctx.state["bots"][name] or {}).get("from")
        if folder:
            if zenith_procs(folder, procs, ctx.self_pids):
                problems.append("ZenithProxy %s running again, same account (rerun "
                                "sudo dripleaf-setup)" % folder)
            else:
                facts.append("Zenith stopped")
        if problems:
            bad += 1
            note("%-14s %s" % (name, "; ".join(problems)))
        else:
            good("%-14s running, boot on, %s" % (name, ", ".join(facts)))
    say("")
    if bad:
        note("%d of %d bot%s with problems (above)." % (bad, len(names), "" if len(names) == 1
                                                         else "s"))
    else:
        good(_c("1", "All %d bot%s OK." % (len(names), "" if len(names) == 1 else "s")))
    return not bad


# ------------------------------------------------------------------ hub


def tailscale_ip(ctx, args):
    if getattr(args, "tailscale_ip", None):
        return args.tailscale_ip
    out = ctx.look(["tailscale", "ip", "-4"]) or ""
    ts = re.compile(r"100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d+\.\d+")
    ips = [ip for ip in out.split() if ts.fullmatch(ip)]
    return ips[0] if ips else None


def hub_unit(python="/usr/bin/python3"):
    return """[Unit]
Description=Dripleaf hub (players' API for every bot)
After=network-online.target tailscaled.service
Wants=network-online.target

[Service]
# its own throwaway user: it can't read the bots' passwords or tokens
DynamicUser=yes
LoadCredential=hub.json:/opt/dripleaf/hub.json
ExecStart={python} -I /opt/dripleaf/bin/dripleaf_hub.py ${{CREDENTIALS_DIRECTORY}}/hub.json
Restart=always
RestartSec=5
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=yes
# "-": a VPS that only runs the hub has no bots folder
InaccessiblePaths=-/opt/dripleaf/bots
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
# AF_UNIX: name lookups that go through systemd-resolved or nscd
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
SystemCallFilter=@system-service
CapabilityBoundingSet=
MemoryMax=128M

[Install]
WantedBy=multi-user.target
""".format(python=python)


def peer_name(host, name):
    """host.bot, at most 32 characters (the hub's limit): the host part is
    shortened first, and left out if the bot's name alone is that long."""
    room = 32 - len(name) - 1
    return "%s.%s" % (host[:room], name) if room > 0 and host else name[:32]


def hub(ctx, args):
    """--hub: open each bot's peer listener on this VPS's Tailscale address,
    write hub-peers.json, and (if wanted) run the hub here."""
    step("Hub (Tailscale)")
    ip = tailscale_ip(ctx, args)
    if not ip:
        raise Stop("Tailscale isn't up on this VPS.",
                   "install Tailscale (tailscale.com/download), run: sudo tailscale up. "
                   "Then rerun.")
    host = slug(socket.gethostname())[:16] or "vps"
    peers, changed = [], []
    for name in sorted(ctx.state.get("bots", {})):
        path = os.path.join(ctx.bot_dir(name), "config.json")
        cfg = load_json(path)
        bind = dig(cfg or {}, "api", "bind", default="")
        if not isinstance(bind, str) or not bind.rsplit(":", 1)[-1].isdigit():
            note("%s: no API port in config, skipped." % name)
            continue
        api = cfg["api"]
        want = "%s:%d" % (ip, int(bind.rsplit(":", 1)[1]) + PEER_PORT_OFFSET)
        if api.get("peer_bind") != want or len(api.get("peer_password", "")) < 16:
            api["peer_bind"] = want
            if len(api.get("peer_password", "")) < 16:
                api["peer_password"] = secrets.token_urlsafe(24)
            if not ctx.dry:
                write_json(path, cfg, mode=0o600)
                own(ctx, path)
            changed.append(name)
        peers.append({"name": peer_name(host, name), "url": "http://" + want,
                      "password": api["peer_password"]})
    if not peers and not args.peers:
        raise Stop("no bots on this VPS.", "add one first: sudo dripleaf-setup --add, or "
                   "run the hub here for other VPSes' bots: --hub --peers FILE")
    for name in ctx.state.get("bots", {}):
        cfg = load_json(os.path.join(ctx.bot_dir(name), "config.json"), {}) or {}
        bind = dig(cfg, "api", "bind")
        if isinstance(bind, str) and bind.endswith(":%d" % HUB_PORT):
            raise Stop("bot %s uses port %d, the hub's port." % (name, HUB_PORT),
                       "change its api.bind port (e in sudo dripleaf), then rerun.")
    mine = os.path.join(ctx.opt, "hub-peers.json")
    if peers and not ctx.dry:
        write_json(mine, peers, mode=0o600)
    if peers:
        good("Peers: %s (%d bots). Secret: copy only over SSH." % (mine, len(peers)))
    if changed:
        restart_when_idle(ctx, changed)
    if not ask_yes(ctx, "Run the hub on this VPS?", default=bool(args.peers)):
        info("On the hub VPS: copy %s there, run sudo dripleaf-setup --hub --peers FILE" % mine)
        return
    path = os.path.join(ctx.opt, "hub.json")
    old = load_json(path, {}) or {}
    by_name = {p["name"]: p for p in old.get("peers", []) if isinstance(p, dict) and "name" in p}
    for f in args.peers:
        extra = load_json(f)
        if not isinstance(extra, list):
            raise Stop("%s isn't a hub-peers.json." % f, "copy the file again.")
        if not all(isinstance(p, dict) for p in extra):
            raise Stop("%s isn't a hub-peers.json." % f, "copy the file again.")
        for p in extra:
            by_name[str(p.get("name", ""))] = p
    for p in peers:
        by_name[p["name"]] = p
    cfg = {"bind": "127.0.0.1:%d" % HUB_PORT,
           "peers": sorted(by_name.values(), key=lambda p: str(p.get("name", "")))}
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    try:
        import dripleaf_hub
    except ImportError:
        raise Stop("dripleaf_hub.py is missing (older release).",
                   "run sudo dripleaf-setup --update, then rerun.") from None
    try:
        dripleaf_hub.check_config(cfg)
    except ValueError as e:
        raise Stop("hub config: %s." % e, "fix the peers file, rerun.") from None
    # LoadCredential= (how the hub gets its config) is systemd 247 or newer
    version = re.match(r"systemd (\d+)", ctx.look(["systemctl", "--version"]) or "")
    if version and int(version.group(1)) < 247:
        raise Stop("the hub needs systemd 247 or newer; this server has %s."
                   % version.group(1),
                   "run the hub on a newer VPS (Ubuntu 22.04, Debian 12 or later) and "
                   "copy this one's hub-peers.json there.")
    if ctx.dry:
        info("(dry run) would write %s with %d bots, start dripleaf-hub"
             % (path, len(cfg["peers"])))
        return
    write_json(path, cfg, mode=0o600)  # root's; systemd hands it to the hub
    write_text(ctx.p("/etc/systemd/system/dripleaf-hub.service"),
               hub_unit(sys.executable if not ctx.test else "/usr/bin/python3"))
    systemctl(ctx, "daemon-reload")
    systemctl(ctx, "enable", "dripleaf-hub")
    systemctl(ctx, "restart", "dripleaf-hub")
    good("Hub on 127.0.0.1:%d, %d bots." % (HUB_PORT, len(cfg["peers"])))
    info("Players (HTTPS): sudo tailscale funnel --bg %d" % HUB_PORT)
    info("Tailnet only:    sudo tailscale serve --bg %d" % HUB_PORT)


def finish(ctx):
    if not ctx.dry and "auto_update" not in ctx.state and ctx.state["bots"]:
        say("")
        on = ask_yes(ctx, "Auto-update daily? (bots restart only when idle)")
        set_auto_update(ctx, on)
    if ctx.dry:
        step("Done")
        info("Dry run: nothing changed.")
        return
    verify(ctx)
    step("Done")
    info("Panel:     " + _c("1", "sudo dripleaf"))
    info("Add bot:   sudo dripleaf-setup --add")
    info("Check:     sudo dripleaf-setup --verify")
    info("Update:    sudo dripleaf-setup --update")
    info("Hub:       sudo dripleaf-setup --hub")
    info("Backups:   %s/backups (ZenithProxy files untouched)" % ctx.opt)
    info("Undo:      sudo systemctl disable --now dripleaf-NAME, then start ZenithProxy")


def lock_or_stop(ctx):
    """One setup at a time (the daily update and someone at the keyboard)."""
    if ctx.dry:
        return
    import fcntl
    os.makedirs(ctx.opt, exist_ok=True)
    f = open(os.path.join(ctx.opt, ".setup.lock"), "w")
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        raise Stop("dripleaf-setup is already running (maybe the daily update).",
                   "wait for it to finish (journalctl -u dripleaf-update -f), then run this "
                   "again.") from None
    ctx.lock_file = f  # held until the program ends (exec closes it; the new
    # setup program after a self-update takes it again)


def main(argv=None):
    ap = argparse.ArgumentParser(
        prog="dripleaf-setup",
        description="Set up Dripleaf pearl puller bots, or move ZenithProxy bots over.")
    ap.add_argument("--add", action="store_true", help="add a new bot")
    ap.add_argument("--login", metavar="NAME", help="sign a bot in to Microsoft again")
    ap.add_argument("--update", action="store_true",
                    help="get the newest dripleaf and pearl puller program")
    ap.add_argument("--auto-update", choices=("on", "off"),
                    help="update by itself once a day (bots restart only when idle)")
    ap.add_argument("--verify", action="store_true",
                    help="check every bot is running, online and set up right")
    ap.add_argument("--auto", action="store_true", help=argparse.SUPPRESS)  # the timer
    ap.add_argument("--check-update", action="store_true", help=argparse.SUPPRESS)
    ap.add_argument("--tools-updated", action="store_true", help=argparse.SUPPRESS)
    ap.add_argument("--hub", action="store_true",
                    help="let a hub use these bots over Tailscale; optionally run the hub")
    ap.add_argument("--peers", action="append", default=[], metavar="FILE",
                    help="with --hub: another VPS's hub-peers.json")
    ap.add_argument("--tailscale-ip", help=argparse.SUPPRESS)  # test mode
    ap.add_argument("--dry-run", action="store_true", help="only show what would happen")
    ap.add_argument("--yes", action="store_true", help="take every suggested answer")
    ap.add_argument("--search", action="append", default=[], metavar="DIR",
                    help="also look for ZenithProxy here")
    ap.add_argument("--binary", metavar="PATH", help="install this pearl_puller program")
    ap.add_argument("--from-source", action="store_true", help="always build the program")
    ap.add_argument("--no-network", action="store_true",
                    help="don't look up player names or download anything")
    ap.add_argument("--root", metavar="DIR", help=argparse.SUPPRESS)  # test mode
    ap.add_argument("--repo", help=argparse.SUPPRESS)
    ap.add_argument("--ref", help=argparse.SUPPRESS)
    args = ap.parse_args(argv)
    args.argv = list(sys.argv[1:] if argv is None else argv)
    ctx = Ctx(args)
    if args.check_update:
        check_update(ctx, args)
        return 0
    say(_c("1;32", "Dripleaf pearl puller setup") +
        (_c("33", "  (dry run: nothing will be changed)") if ctx.dry else "") +
        (_c("33", "  (test mode in %s)" % ctx.root) if ctx.test else ""))
    try:
        if os.name != "posix" or not os.path.isdir("/proc"):
            raise Stop("this only works on a Linux server.", "run it on your VPS.")
        if not ctx.test and not ctx.dry and os.geteuid() != 0:
            raise Stop("this needs to run as the administrator (root).",
                       "run it again with sudo in front: sudo dripleaf-setup")
        if not ctx.test and not shutil.which("systemctl"):
            raise Stop("this server doesn't use systemd, which keeps the bots running.",
                       "use a VPS with a common Linux (Ubuntu, Debian, Fedora...).")
        lock_or_stop(ctx)
        if args.auto_update:
            set_auto_update(ctx, args.auto_update == "on")
        elif args.login:
            relogin(ctx, slug(args.login))
        elif args.add:
            add_bot(ctx, args)
        elif args.hub:
            hub(ctx, args)
        elif args.update:
            update(ctx, args)
        elif args.verify:
            return 0 if verify(ctx) else 1
        else:
            convert(ctx, args)
    except Stop as e:
        say("")
        say(_c("1;31", "Problem: ") + e.problem)
        say(_c("1", "What to do: ") + e.fix)
        say("Safe to rerun sudo dripleaf-setup: it resumes.")
        return 1
    except KeyboardInterrupt:
        say("")
        say("Stopped. Safe to rerun sudo dripleaf-setup: it resumes.")
        return 130
    except Exception:  # a bug: keep the details, show something readable
        import traceback
        log = os.path.join(ctx.opt, "logs", "setup-error.log")
        try:
            os.makedirs(os.path.dirname(log), exist_ok=True)
            with open(log, "a") as f:
                f.write("\n%s\n%s" % (time.ctime(), traceback.format_exc()))
        except OSError:
            log = None
        say("")
        say(_c("1;31", "Problem: ") + "something unexpected went wrong: %s" % sys.exc_info()[1])
        say(_c("1", "What to do: ") + "run sudo dripleaf-setup again; it continues where it "
            "stopped. If it happens again, report it with %s." % (log or "the text above"))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
