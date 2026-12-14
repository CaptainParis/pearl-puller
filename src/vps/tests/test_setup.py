"""Setup tests in test mode (--root): a fake server folder, nothing on the
real system is changed and no system command is run.

Run: python3 -m unittest discover -s vps/tests
"""

import builtins
import contextlib
import io
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, ".."))
import dripleaf_setup as setup  # noqa: E402


def read(path):
    with open(path) as f:
        return f.read()


def load(path):
    return json.loads(read(path))


def run(root, *args, answers=None):
    """main() in test mode; returns (exit code, output)."""
    out = io.StringIO()
    feed = iter(answers or [])

    def fake_input(prompt=""):
        out.write(prompt)
        try:
            return next(feed)
        except StopIteration:
            raise EOFError from None

    with contextlib.redirect_stdout(out), mock.patch.object(builtins, "input", fake_input):
        code = setup.main(["--root", root, "--no-network"] + list(args))
    return code, out.getvalue()


class SetupTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="dripleaf-setup-test-")
        self.root = os.path.join(self.tmp, "vps")
        os.makedirs(self.root)
        self.program = os.path.join(self.tmp, "pearl_puller")
        with open(self.program, "w") as f:
            f.write("#!/bin/sh\nexit 0\n")
        os.chmod(self.program, 0o755)

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def opt(self, *parts):
        return os.path.join(self.root, "opt", "dripleaf", *parts)

    def add(self, name, server="play.example.com"):
        # name, server, Microsoft? no, player name, home, players, webhook,
        # right? yes, auto-update? no (asked once)
        return run(self.root, "--add", "--binary", self.program,
                   answers=[name, server, "n", "Bot_" + name[:10], "", "", "", "y", "n"])

    def test_fresh_add_runs_without_a_barrel(self):
        code, out = self.add("one")
        self.assertEqual(code, 0, out)
        cfg = load(self.opt("bots", "one", "config.json"))
        # a bot is complete without any supplies barrel
        self.assertNotIn("supplies", cfg)
        self.assertNotIn("barrel", json.dumps(cfg))
        self.assertEqual(cfg["auth"], "offline")
        self.assertTrue(cfg["api"]["bind"].startswith("127.0.0.1:"))
        self.assertFalse(cfg["chat"]["public_commands"])
        for secret in (self.opt("bots", "one", "config.json"), self.opt("state.json")):
            self.assertEqual(stat.S_IMODE(os.stat(secret).st_mode), 0o600, secret)
        self.assertEqual(stat.S_IMODE(os.stat(self.opt("bots", "one")).st_mode), 0o750)
        unit = read(os.path.join(self.root, "etc/systemd/system/dripleaf-one.service"))
        self.assertIn("User=dripleaf", unit)
        self.assertIn("ReadWritePaths=/opt/dripleaf/bots/one", unit)
        self.assertNotIn("barrel", out.lower())

    def test_second_bot_gets_its_own_ports_and_rerun_keeps_config(self):
        self.assertEqual(self.add("one")[0], 0)
        first = load(self.opt("bots", "one", "config.json"))
        self.assertEqual(self.add("two")[0], 0)
        second = load(self.opt("bots", "two", "config.json"))
        p1 = int(first["api"]["bind"].rsplit(":", 1)[1])
        p2 = int(second["api"]["bind"].rsplit(":", 1)[1])
        self.assertNotEqual(p1, p2)
        self.assertNotIn(p2, (p1 + setup.PEER_PORT_OFFSET, p1 - setup.PEER_PORT_OFFSET))
        # the same name again is refused, and the first config is untouched
        code, out = run(self.root, "--add", "--binary", self.program, answers=["one"])
        self.assertEqual(code, 1)
        self.assertIn("Name one taken.", out)
        self.assertEqual(load(self.opt("bots", "one", "config.json")), first)

    def test_dry_run_writes_nothing(self):
        code, out = run(self.root, "--add", "--dry-run", "--binary", self.program,
                        answers=["one", "play.example.com", "n", "Bot", "", "", "", "y"])
        self.assertEqual(code, 0, out)
        self.assertFalse(os.path.exists(self.opt()))

    def test_ports_leave_room_for_the_peer_listener(self):
        taken = set(setup.RESERVED_PORTS) | {setup.HUB_PORT}
        taken.add(setup.FIRST_API_PORT + setup.PEER_PORT_OFFSET)  # something else on 8195
        port = setup.next_port(None, taken)
        self.assertNotEqual(port, setup.FIRST_API_PORT)
        self.assertNotIn(port + setup.PEER_PORT_OFFSET, taken - {port, port + setup.PEER_PORT_OFFSET})
        self.assertIn(port + setup.PEER_PORT_OFFSET, taken)
        self.assertNotEqual(setup.next_port(None, taken), port)

    def test_new_bot_name_suggestion_is_free(self):
        names = {"pearls", "pearls-3", "x"}
        with mock.patch.object(setup, "ask_name", lambda ctx, default, taken: default), \
                mock.patch.object(setup, "ask_server", lambda ctx, d="": "a.example"), \
                mock.patch.object(setup, "ask_yes", lambda *a, **k: False), \
                mock.patch.object(setup, "ask", lambda ctx, q, d="": d or "Bot"), \
                mock.patch.object(setup, "ask_pos", lambda *a, **k: None), \
                mock.patch.object(setup, "ask_players", lambda *a, **k: ([], [])), \
                mock.patch.object(setup, "ask_hook", lambda *a, **k: ""):
            ctx = types.SimpleNamespace(yes=False)
            self.assertEqual(setup.plan_new(ctx, names)["name"], "pearls-2")

    def test_peer_names_fit_the_hub(self):
        self.assertEqual(setup.peer_name("vps", "one"), "vps.one")
        long = "b" * 32
        self.assertEqual(setup.peer_name("myhost", long), long)
        self.assertEqual(setup.peer_name("averylonghostname", "stash-north-of-spawn-bot"),
                         "averylo.stash-north-of-spawn-bot")

    def test_hub_with_long_bot_name(self):
        self.assertEqual(self.add("longbotname-for-the-stash-north")[0], 0)
        peers = os.path.join(self.tmp, "peers.json")
        with open(peers, "w") as f:
            json.dump([{"name": "o.b", "url": "http://100.100.9.9:8195",
                        "password": "0123456789abcdefgh"}], f)
        code, out = run(self.root, "--hub", "--yes", "--tailscale-ip", "100.64.0.9",
                        "--peers", peers)
        self.assertEqual(code, 0, out)
        hub = load(self.opt("hub.json"))
        self.assertEqual(len(hub["peers"]), 2)
        self.assertEqual(stat.S_IMODE(os.stat(self.opt("hub.json")).st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(os.stat(self.opt("hub-peers.json")).st_mode), 0o600)
        cfg = load(self.opt("bots", "longbotname-for-the-stash-north", "config.json"))
        port = int(cfg["api"]["bind"].rsplit(":", 1)[1])
        self.assertEqual(cfg["api"]["peer_bind"], "100.64.0.9:%d" % (port + setup.PEER_PORT_OFFSET))
        self.assertGreaterEqual(len(cfg["api"]["peer_password"]), 16)

    def test_hub_only_vps_and_bad_peer_files(self):
        peers = os.path.join(self.tmp, "peers.json")
        with open(peers, "w") as f:
            json.dump([{"name": "o.b", "url": "http://100.100.9.9:8195",
                        "password": "0123456789abcdefgh"}], f)
        code, out = run(self.root, "--hub", "--yes", "--tailscale-ip", "100.64.0.9",
                        "--peers", peers)
        self.assertEqual(code, 0, out)
        self.assertEqual([p["name"] for p in load(self.opt("hub.json"))["peers"]],
                         ["o.b"])
        self.assertFalse(os.path.exists(self.opt("hub-peers.json")))
        unit = read(os.path.join(self.root, "etc/systemd/system/dripleaf-hub.service"))
        self.assertIn("InaccessiblePaths=-/opt/dripleaf/bots", unit)
        for bad in ([1, 2], {"x": 1}, [{"name": 5, "url": "x", "password": "y"}]):
            with open(peers, "w") as f:
                json.dump(bad, f)
            code, out = run(self.root, "--hub", "--yes", "--tailscale-ip", "100.64.0.9",
                            "--peers", peers)
            self.assertEqual(code, 1, bad)
            self.assertNotIn("unexpected", out, bad)
        # no bots and no peers: nothing to do
        code, out = run(self.root, "--hub", "--yes", "--tailscale-ip", "100.64.0.9")
        self.assertEqual(code, 1)
        self.assertIn("no bots", out)

    def test_ctrl_c_is_a_clean_stop(self):
        def interrupt(*a, **k):
            raise KeyboardInterrupt
        with mock.patch.object(setup, "add_bot", interrupt):
            code, out = run(self.root, "--add")
        self.assertEqual(code, 130)
        self.assertIn("Safe to rerun", out)

    def ctx(self):
        return setup.Ctx(types.SimpleNamespace(root=self.root, dry_run=False, yes=True,
                                               no_network=True, search=[], repo=None,
                                               ref=None))

    def zenith(self, folder, cfg=None):
        d = os.path.join(self.root, folder.lstrip("/"))
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "config.json"), "w") as f:
            json.dump(cfg or {"authentication": {"accountType": "offline", "username": "Z"}}, f)
        open(os.path.join(d, "launch"), "w").close()
        return d

    def test_home_or_system_folder_is_not_an_install(self):
        for top in ("/root", "/home/bob", "/opt", "/srv"):
            self.zenith(top)
        inner = self.zenith("/srv/zenith")
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            found = setup.find_zenith_folders(self.ctx())
        self.assertEqual(found, [os.path.realpath(inner)])
        self.assertIn("Skipped /root: ZenithProxy is right in a home", out.getvalue())
        self.assertIn("Skipped /home/bob:", out.getvalue())

    def stop(self, cgroup, others=()):
        """stop_zenith on a java in `cgroup`, under a sh wrapper in the same
        group, beside `others` (more processes in that group)."""
        folder = self.zenith("/root/zenith")
        os.makedirs(self.opt("backups"), exist_ok=True)
        sh = {"pid": 4241, "ppid": 1, "comm": "start.sh", "cmd": ["/bin/sh", "/usr/local/start.sh"],
              "cwd": "/", "exe": "/usr/bin/sh", "cgroup": cgroup, "uid": 0}
        proc = {"pid": 4242, "ppid": 4241, "comm": "java", "cmd": ["java"],
                "cwd": "/root/zenith", "exe": "/usr/bin/java", "cgroup": cgroup, "uid": 0}
        procs = {p["pid"]: p for p in [sh, proc] + [dict(p, cgroup=cgroup) for p in others]}
        out = io.StringIO()
        with contextlib.redirect_stdout(out), \
                mock.patch.object(setup, "all_procs", lambda: procs), \
                mock.patch.object(setup, "zenith_procs", lambda *a: [proc]):
            setup.stop_zenith(self.ctx(), {"folder": folder}, "z", None)
        return out.getvalue()

    def unit(self, path, text):
        path = os.path.join(self.root, path.lstrip("/"))
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write("[Service]\n" + text)
        return path

    def test_a_cron_started_zenith_does_not_turn_off_cron(self):
        out = self.stop("0::/system.slice/cron.service\n")
        self.assertNotIn("disable", out)
        self.assertIn("started from cron or a script (its autostart line is handled "
                      "separately); not turning off cron.service", out)
        self.assertIn("kill -TERM 4242", out)

    def test_an_admin_made_unit_for_the_folder_is_turned_off(self):
        self.unit("/etc/systemd/system/zen.service",
                  "WorkingDirectory=/root/zenith\nExecStart=/usr/bin/java -jar x.jar\n")
        out = self.stop("0::/system.slice/zen.service\n")
        self.assertIn("disable --now zen.service", out)

    def test_a_packaged_place_unit_naming_the_folder_is_turned_off(self):
        # in /lib, and ExecStart with systemd's "-" (failure ignored) prefix
        self.unit("/lib/systemd/system/zen.service", "ExecStart=-/root/zenith/launch\n")
        out = self.stop("0::/system.slice/zen.service\n")
        self.assertEqual(out.count("disable --now zen.service"), 1, out)
        self.assertTrue(setup.mentions_folder("ExecStartPre=-/root/zenith/x", "/root/zenith"))
        self.assertTrue(setup.mentions_folder("ExecStart=!@/root/zenith/x", "/root/zenith"))
        self.assertFalse(setup.mentions_folder("a-/root/zenith", "/root/zenith"))
        self.assertFalse(setup.mentions_folder("-/root/zenith2", "/root/zenith"))

    def script(self, text):
        path = os.path.join(self.root, "usr/local/start.sh")
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write("#!/bin/sh\n" + text)

    def test_a_wrapper_script_unit_only_when_it_runs_nothing_else(self):
        self.unit("/etc/systemd/system/zw.service", "ExecStart=/usr/local/start.sh\n")
        self.script("cd /root/zenith\nexport JAVA_OPTS=-Xmx2G\nexec screen -DmS zenith ./launch\n")
        out = self.stop("0::/system.slice/zw.service\n")
        self.assertIn("disable --now zw.service", out)
        web = {"pid": 5000, "ppid": 1, "comm": "nginx", "cmd": ["nginx"], "cwd": "/",
               "exe": "/usr/sbin/nginx", "uid": 0}
        out = self.stop("0::/system.slice/zw.service\n", others=[web])
        self.assertNotIn("disable", out)
        self.assertIn("Service zw.service stays on", out)

    def test_common_wrappers_are_suggested_off(self):
        self.unit("/etc/systemd/system/zw.service",
                  "ExecStartPre=/bin/sleep 10\nExecStart=/bin/bash /usr/local/start.sh\n")
        for body in ("cd /root/zenith\nwhile true; do ./launch; sleep 5; done\n",
                     "echo starting\ncd /root/zenith\ntmux new -d -s zenith './launch'\n",
                     "exec /root/zenith/launch\n",
                     "cd /root/zenith && screen -dmS zenith ./launch\n",
                     'JAVA_OPTS="-Xmx2G -Xms1G"\ntrap "" HUP\ncd /root/zenith\nchmod +x launch\n'
                     './launch 2>&1 | tee log.txt\n',
                     "tmux new-session -d -s zenith -c /root/zenith\n"
                     "tmux send-keys -t zenith ./launch Enter\n"):
            self.script(body)
            out = self.stop("0::/system.slice/zw.service\n")
            self.assertIn("disable --now zw.service", out, body)

    def test_a_boot_unit_that_does_other_jobs_stays_on(self):
        self.unit("/etc/systemd/system/zw.service", "ExecStart=/usr/local/start.sh\n")
        for job in ("iptables -A INPUT -p tcp --dport 25565 -j ACCEPT\n",
                    "echo 1 > /proc/sys/net/ipv4/ip_forward\n",
                    "if ! mountpoint -q /mnt; then mount /mnt; fi\n",
                    "mount /dev/sdb1 /root/zenith\n",
                    "set-fan-speed 3\n",
                    "if [ -x /root/net.sh ]; then /root/net.sh; fi\n",
                    "exec /usr/local/bin/other-job &\n",
                    "echo never | tee /sys/kernel/mm/transparent_hugepage/enabled\n",
                    "echo x | iptables-restore\n",
                    "echo 1.2.3.4 h | tee --append /etc/hosts\n",
                    'X="$(mount /dev/sdb /mnt)"\n'):
            self.script(job + "cd /root/zenith && screen -dmS zenith ./launch\n")
            out = self.stop("0::/system.slice/zw.service\n")
            self.assertNotIn("disable", out, job)
            self.assertIn("kill -TERM 4242", out)

    def test_a_template_unit_turns_off_its_instance(self):
        self.unit("/etc/systemd/system/zenith@.service", "WorkingDirectory=/root/zenith\n")
        wants = os.path.join(self.root, "etc/systemd/system/multi-user.target.wants")
        os.makedirs(wants)
        os.symlink("../zenith@.service", os.path.join(wants, "zenith@a.service"))
        out = self.stop("0::/system.slice/system-zenith.slice/zenith@a.service\n")
        self.assertEqual(out.count("disable --now zenith@a.service"), 1, out)
        self.assertNotIn("zenith@.service", out)

    def test_pearl_plus_bots_asked_once_more_for_plain_public_lines(self):
        bot = self.opt("bots/b")
        os.makedirs(bot, exist_ok=True)
        path = os.path.join(bot, "config.json")
        with open(path, "w") as f:
            json.dump({"whitelist": [], "chat": {"public_commands": True,
                                                 "commands": {"pull": ["load"]}}}, f)
        ctx = self.ctx()
        ctx.state["zenith"]["/root/zenith"] = {"pearl_plus_asked": True}
        z = {"folder": "/root/zenith", "pearl_plus": []}
        with mock.patch.object(setup, "ask_yes", lambda *a, **k: True), \
                mock.patch.object(setup, "own", lambda *a: None), \
                contextlib.redirect_stdout(io.StringIO()):
            setup.offer_pearl_plus(ctx, z, "b")
        with open(path) as f:
            chat = json.load(f)["chat"]
        self.assertTrue(chat["public_system_chat"])
        self.assertEqual(ctx.state["zenith"]["/root/zenith"]["pearl_plus_asked"], 2)
        with mock.patch.object(setup, "ask_yes", lambda *a, **k: self.fail("asked twice")):
            setup.offer_pearl_plus(ctx, z, "b")

    def test_cron_line_turned_off_not_its_commented_copy(self):
        tab = os.path.join(self.root, "etc/crontab")
        os.makedirs(os.path.dirname(tab), exist_ok=True)
        with open(tab, "w") as f:
            f.write("#@reboot /root/zenith/launch\n@reboot /root/zenith/launch\n")
        self.stop("")
        self.assertEqual(read(tab), "#@reboot /root/zenith/launch\n"
                         "# turned off by dripleaf-setup: @reboot /root/zenith/launch\n")

    def test_odd_zenith_config_values(self):
        odd = self.zenith("/root/odd", {
            "authentication": {"accountType": "offline", "username": 123, "email": 5},
            "client": {"server": {"address": "a.example", "port": "abc"},
                       "extra": {"waypoints": {"waypoints": [{"id": "home", "y": 1, "z": 2}]}}},
            "server": {"extra": {"whitelist": [1]}}})
        z = setup.read_zenith_or_skip(odd)
        self.assertEqual((z["username"], z["server"], z["waypoints"]), ("Unknown", "a.example", []))
        bad = self.zenith("/root/bad", {"authentication": {}, "client": {
            "extra": {"pearlLoader": {"pearls": 5}}}})
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertIsNone(setup.read_zenith_or_skip(bad))
        self.assertIn("Skipped", out.getvalue())

    def test_auth_cache_stays_in_the_bot_folder(self):
        ctx = self.ctx()
        with contextlib.redirect_stdout(io.StringIO()):
            for bad in ("/etc/shadow", "../x", "..", "a/b", 5):
                self.assertEqual(setup.auth_cache(ctx, "b", {"auth_cache": bad}),
                                 os.path.join(ctx.bot_dir("b"), "azalea-auth.json"), bad)
        self.assertEqual(setup.auth_cache(ctx, "b", {"auth_cache": "mine.json"}),
                         os.path.join(ctx.bot_dir("b"), "mine.json"))

    def test_chambers_file_stays_in_the_bot_folder(self):
        ctx = self.ctx()
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            for bad in ("/etc/shadow", "../x", "a/b", 5):
                self.assertEqual(setup.bot_file(ctx, "b", {"chambers_file": bad},
                                                "chambers_file", "chambers.json"),
                                 os.path.join(ctx.bot_dir("b"), "chambers.json"), bad)
        self.assertIn("odd chambers_file", out.getvalue())
        self.assertEqual(setup.bot_file(ctx, "b", {"chambers_file": "c.json"},
                                        "chambers_file", "chambers.json"),
                         os.path.join(ctx.bot_dir("b"), "c.json"))
        # the halfway-move rename of a bot's files keeps to its folder too
        bot = ctx.bot_dir("b")
        os.makedirs(bot)
        with open(os.path.join(bot, "config.json"), "w") as f:
            json.dump({"account": "Z", "chambers_file": "../../../outside.json"}, f)
        outside = os.path.join(self.root, "outside.json")
        open(outside, "w").close()
        ctx.state["zenith"][os.path.join(self.root, "x")] = {"name": "b"}
        inner = self.zenith("/x/zenith")
        with contextlib.redirect_stdout(io.StringIO()):
            setup.adopt_halfway(ctx, [inner])
        self.assertTrue(os.path.exists(outside))
        self.assertTrue(os.path.exists(os.path.join(bot, "config.json.halfway")))

    def test_old_program_from_the_running_file(self):
        ctx = types.SimpleNamespace(test=False, look=lambda cmd: "%d\n" % os.getpid())
        with mock.patch.object(setup, "binary", lambda c: os.path.realpath("/proc/self/exe")):
            self.assertFalse(setup.runs_old_program(ctx, "b"))
        with mock.patch.object(setup, "binary", lambda c: self.program):
            self.assertTrue(setup.runs_old_program(ctx, "b"))

    def test_install_sh(self):
        sh = os.path.join(HERE, "..", "install.sh")
        self.assertEqual(subprocess.run(["sh", "-n", sh]).returncode, 0)


if __name__ == "__main__":
    unittest.main()
