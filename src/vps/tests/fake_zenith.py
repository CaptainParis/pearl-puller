#!/usr/bin/env python3
"""Make a fake VPS with two ZenithProxy installs, for trying dripleaf_setup.py
in test mode without touching the real system:

    python3 tests/fake_zenith.py /path/to/fakevps
    python3 dripleaf_setup.py --root /path/to/fakevps --dry-run --yes --no-network

- /root/ZenithProxy: native launcher, offline account ZenBot on
  127.0.0.1:25565, a whitelist, three pearl loader entries (one that can't be
  matched to a player), a "home" waypoint and an @reboot line in /etc/crontab.
- /home/steve/zenith2: Python launcher, Microsoft (device code) account
  SteveBot, no whitelist, a Discord webhook in a plugin's settings, and a
  systemd unit.

The Discord webhook is fake (id 1). Nothing here connects anywhere.
"""

import hashlib
import json
import os
import sys
import uuid


def offline(name):
    d = bytearray(hashlib.md5(("OfflinePlayer:" + name).encode()).digest())
    d[6] = (d[6] & 0x0F) | 0x30
    d[8] = (d[8] & 0x3F) | 0x80
    return str(uuid.UUID(bytes=bytes(d)))


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def entry(name):
    return {"username": name, "uuid": offline(name), "lastRefreshed": 1796000000}


def zenith_config(account_type, username, address, port, whitelist, pearls, extra=None):
    cfg = {
        "warning": "comments are not allowed",
        "authentication": {"accountType": account_type, "email": "not@set.com",
                           "password": "abc123", "username": username, "prio": False},
        "client": {
            "server": {"address": address, "port": port},
            "extra": {
                "pearlLoader": {"pearls": pearls, "returnToStartPos": True,
                                "doubleClick": False},
                "waypoints": {"waypoints": [
                    {"id": "home", "dimension": "OVERWORLD", "x": 9, "y": -49, "z": 3},
                    {"id": "nether", "dimension": "NETHER", "x": 1, "y": 64, "z": 1}]},
                "friendsList": [entry("Carol")],
            },
        },
        "server": {
            "bind": {"address": "0.0.0.0", "port": 25566},
            "extra": {"whitelist": {"enable": bool(whitelist),
                                    "whitelist": [entry(n) for n in whitelist],
                                    "kickmsg": "no whitelist?", "autoAddClient": True,
                                    "blacklist": []}},
        },
        "discord": {"enable": False, "token": "", "channelId": "", "prefix": "."},
    }
    cfg.update(extra or {})
    return json.dumps(cfg, indent=2)


def main(root):
    root = os.path.abspath(root)
    z1 = root + "/root/ZenithProxy"
    write(z1 + "/launch", "#!/bin/sh\necho native launcher\n")
    os.chmod(z1 + "/launch", 0o755)
    write(z1 + "/launch_config.json", json.dumps({
        "auto_update": True, "auto_update_launcher": True, "release_channel": "linux.1.21.4",
        "version": "3.0.0", "local_version": "3.0.0", "repo_owner": "rfresh2",
        "repo_name": "ZenithProxy"}, indent=2))
    write(z1 + "/launcher/ZenithProxy", "binary\n")
    write(z1 + "/log/latest.log", "[INFO] Connected\n")
    write(z1 + "/config.json", zenith_config(
        "offline", "ZenBot", "127.0.0.1", 25565, ["Alice", "Bob"],
        [{"id": "Alice", "x": 8, "y": -58, "z": 0},
         {"id": "Bob-base", "x": 11, "y": -58, "z": 0},
         {"id": "the lever!", "x": 14, "y": -58, "z": 0}]))
    write(root + "/etc/crontab",
          "SHELL=/bin/sh\n17 * * * * root cd / && run-parts /etc/cron.hourly\n"
          "@reboot root cd /root/ZenithProxy && tmux new -d -s zenith ./launch\n")

    z2 = root + "/home/steve/zenith2"
    write(z2 + "/launch.sh", "#!/bin/sh\npython3 launcher-py.zip \"$@\"\n")
    write(z2 + "/launcher-py.zip", "zip\n")
    write(z2 + "/launch_config.json", json.dumps({"release_channel": "java.1.21.4"}))
    write(z2 + "/launcher/ZenithProxy.jar", "jar\n")
    write(z2 + "/mc_auth_cache.json", "{}\n")
    write(z2 + "/config.json", zenith_config(
        "device_code", "SteveBot", "pearls.example.net", 25565, [],
        [{"id": "Carol", "x": 100, "y": 70, "z": -20}],
        {"plugins": {"notifier": {"hook": "https://discord.com/api/webhooks/1/fake-token"}}}))
    write(root + "/etc/systemd/system/zenith2.service",
          "[Service]\nWorkingDirectory=/home/steve/zenith2\nExecStart=/home/steve/zenith2/launch.sh\n")
    print("fake VPS in " + root)


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "fakevps")
