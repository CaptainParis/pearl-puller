"""Hub tests against a fake bot peer and a fake Mojang session server.

Run: python3 -m unittest discover -s vps/tests
"""

import http.client
import json
import os
import sys
import threading
import unittest
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import dripleaf_hub as hub  # noqa: E402

ALICE = "00000000-0000-0000-0000-000000000001"
PW = "peerpw-0123456789"


class Fake(BaseHTTPRequestHandler):
    calls = []
    extend = False

    def log_message(self, *a):
        pass

    def answer(self, status, obj):
        data = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        Fake.calls.append(("GET", self.path, self.headers.get("Authorization")))
        path, _, query = self.path.partition("?")
        if path == "/hasJoined":
            if "username=alice" in query and "serverId=" in query:
                return self.answer(200, {"id": ALICE.replace("-", ""), "name": "Alice"})
            self.send_response(204)
            self.end_headers()
            return
        if path == "/info":
            return self.answer(200, {"bot": "B", "server": "test", "connected": True, "attached": False})
        if path == "/chambers":
            # a buggy or hostile bot: extra fields must not reach the player
            return self.answer(200, [{"label": "base", "seen_at": 5, "trapdoor": [1, 2, 3], "pos": [1, 2, 3]}])
        if path == "/status":
            return self.answer(200, {"pull": {"kind": "arm", "label": "base", "state": "ready",
                                              "expires_in": 90, "x": 1, "trapdoor": [1, 2, 3]}})
        self.answer(404, {})

    def do_POST(self):
        Fake.calls.append(("POST", self.path, self.headers.get("Authorization")))
        path = self.path.partition("?")[0]
        if path == "/cancel":
            return self.answer(200, {"result": "cancelled"})
        if path == "/standby" and Fake.extend:
            return self.answer(202, {"result": "extended", "expires_in": 120})
        result = {"/arm": "armed", "/standby": "standby"}.get(path, "queued")
        self.answer(202, {"result": result, "place": 1})


class _Body:
    status = 200

    def __init__(self, data):
        self.data = data

    def read(self, n):
        return self.data[:n]

    def __enter__(self):
        return self

    def __exit__(self, *a):
        return False


def serve(handler, hub_obj=None):
    srv = hub.Server(("127.0.0.1", 0), hub_obj) if hub_obj else ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def call(port, method, path, body=None, token=None, headers=None):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method,
                                 data=json.dumps(body).encode() if body is not None else None)
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        with urllib.request.urlopen(req, timeout=5) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"null")


def raw_response(port, method, path, headers=None):
    """Status, headers and body bytes, without urllib's error handling."""
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    c.request(method, path, headers=headers or {})
    r = c.getresponse()
    out = r.status, dict(r.getheaders()), r.read()
    c.close()
    return out


class HubTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.fake = serve(Fake)
        fp = cls.fake.server_address[1]
        cfg = {"bind": "127.0.0.1:0", "peers": [
            {"name": "puller1", "url": f"http://127.0.0.1:{fp}", "password": PW},
            {"name": "down", "url": "http://127.0.0.1:1", "password": PW}]}
        cls.hub = hub.Hub(cfg, session_server=f"http://127.0.0.1:{fp}/hasJoined")
        cls.srv = serve(None, cls.hub)
        cls.port = cls.srv.server_address[1]

    @classmethod
    def tearDownClass(cls):
        cls.srv.shutdown()
        cls.fake.shutdown()

    def setUp(self):
        self.hub.limiter = hub.Limiter()

    def login(self, name="alice"):
        s, r = call(self.port, "POST", "/auth/start", {"name": name})
        self.assertEqual(s, 200)
        self.assertRegex(r["nonce"], r"^[0-9a-f]{32}$")
        return call(self.port, "POST", "/auth/finish", {"name": name, "nonce": r["nonce"]})

    def test_login_list_arm_status(self):
        s, r = self.login()
        self.assertEqual((s, r["uuid"]), (200, ALICE))
        token = r["token"]
        s, r = call(self.port, "GET", "/pearls", token=token)
        self.assertEqual(s, 200)
        self.assertEqual(r["unreachable"], 1)
        self.assertEqual(r["pearls"], [{"bot": "puller1", "server": "test", "label": "base",
                                        "seen_at": 5, "online": True}])
        s, r = call(self.port, "POST", "/arm", {"bot": "puller1", "label": "base"}, token)
        self.assertEqual((s, r), (202, {"result": "armed", "place": 1, "expires_in": 120}))
        posted = [c for c in Fake.calls if c[0] == "POST"][-1]
        self.assertTrue(posted[1].startswith("/arm?player=" + ALICE + "&name=Alice&label=base"), posted)
        self.assertTrue(posted[2].startswith("Basic "))
        s, r = call(self.port, "GET", "/status", token=token)
        self.assertEqual(r["unreachable"], 1)
        self.assertEqual(r["pulls"], [{"bot": "puller1", "kind": "arm", "label": "base", "state": "ready",
                                       "reason": None, "expires_in": 90, "updated": None}])
        self.assertNotIn("trapdoor", json.dumps(r))

    def test_bad_logins(self):
        s, _ = self.login("bob")  # Mojang says no
        self.assertEqual(s, 401)
        s, _ = call(self.port, "POST", "/auth/finish", {"name": "alice", "nonce": "0" * 32})
        self.assertEqual(s, 401)
        s, r = call(self.port, "POST", "/auth/start", {"name": "alice"})
        call(self.port, "POST", "/auth/finish", {"name": "alice", "nonce": r["nonce"]})
        # a nonce works once
        s, _ = call(self.port, "POST", "/auth/finish", {"name": "alice", "nonce": r["nonce"]})
        self.assertEqual(s, 401)
        # bound to the name it was asked for
        s, r = call(self.port, "POST", "/auth/start", {"name": "carol"})
        s, _ = call(self.port, "POST", "/auth/finish", {"name": "alice", "nonce": r["nonce"]})
        self.assertEqual(s, 401)
        self.hub.limiter = hub.Limiter()  # past the 10 logins a minute
        for bad in [{"name": "alice", "nonce": "0" * 40}, {"name": "alice", "nonce": "Z" * 32},
                    {"name": "alice", "nonce": 5}, {"name": "alice", "server_id": "0" * 40}]:
            s, _ = call(self.port, "POST", "/auth/finish", bad)
            self.assertEqual(s, 400, bad)
        s, _ = call(self.port, "GET", "/pearls", token="nope")
        self.assertEqual(s, 401)
        s, _ = call(self.port, "POST", "/auth/start", {"name": "bad name!"})
        self.assertEqual(s, 400)

    def test_bad_actions(self):
        token = self.login()[1]["token"]
        s, _ = call(self.port, "POST", "/pull", {"bot": "nope"}, token)
        self.assertEqual(s, 404)
        s, _ = call(self.port, "POST", "/pull", {"bot": "puller1", "label": "../x"}, token)
        self.assertEqual(s, 400)
        s, _ = call(self.port, "POST", "/arm", {"bot": "down"}, token)
        self.assertEqual(s, 502)

    def test_config_checks(self):
        ok = {"bind": "127.0.0.1:8098", "peers": [{"name": "a", "url": "http://100.64.0.2:8097", "password": PW}]}
        hub.check_config(ok)
        for bad in [{**ok, "bind": "0.0.0.0:8098"},
                    {**ok, "peers": [{"name": "a", "url": "http://8.8.8.8:8097", "password": PW}]},
                    {**ok, "peers": [{"name": "a", "url": "http://100.64.0.2:8097", "password": "short"}]},
                    {**ok, "peers": []}]:
            with self.assertRaises(ValueError):
                hub.check_config(bad)

    def test_slow_client_is_cut(self):
        import socket as so
        old = hub.REQUEST_DEADLINE
        hub.REQUEST_DEADLINE = 0.5
        try:
            c = so.create_connection(("127.0.0.1", self.port))
            c.sendall(b"POST /auth/start HTTP/1.1\r\nContent-Length: 100\r\n\r\n{")
            c.settimeout(3)
            self.assertEqual(c.recv(100), b"")  # closed by the hub, no answer
            c.close()
        finally:
            hub.REQUEST_DEADLINE = old

    def test_mc_hex_digest(self):
        for plain, want in [("Notch", "4ed1f46bbe04bc756bcb17c0c7ce3e4632f06a48"),
                            ("jeb_", "-7c9d5b0044c130109a5d7b5fb5c317c02b4e28c1"),
                            ("simon", "88e16a1019277b15d58faf0541e11910eb756f6")]:
            self.assertEqual(hub.mc_hex_digest(plain.encode()), want)
        n = "0123456789abcdef0123456789abcdef"
        self.assertEqual(hub.server_id_for(n), hub.mc_hex_digest(("dripleaf-hub|" + n).encode()))

    def test_login_asks_mojang_with_the_derived_server_id(self):
        # a nonce without a name works too
        s, r = call(self.port, "POST", "/auth/start", {})
        self.assertEqual(s, 200)
        nonce = r["nonce"]
        s, r = call(self.port, "POST", "/auth/finish", {"name": "alice", "nonce": nonce})
        self.assertEqual(s, 200)
        asked = [c[1] for c in Fake.calls if c[1].startswith("/hasJoined")][-1]
        q = urllib.parse.parse_qs(asked.partition("?")[2])
        self.assertEqual(q["serverId"], [hub.server_id_for(nonce)])
        self.assertEqual(q["username"], ["alice"])

    def test_standby_extend_pull_and_cancel_reach_the_holding_bot(self):
        token = self.login()[1]["token"]
        Fake.extend = False
        s, r = call(self.port, "POST", "/standby", {"bot": "puller1", "label": "base"}, token)
        self.assertEqual((s, r), (202, {"result": "standby", "place": 1, "expires_in": 120}))
        Fake.extend = True
        try:
            # no bot named: the one with the chamber called base
            s, r = call(self.port, "POST", "/standby", {"label": "base"}, token)
        finally:
            Fake.extend = False
        self.assertEqual((s, r), (202, {"result": "extended", "expires_in": 120}))
        self.assertTrue([c for c in Fake.calls if c[0] == "POST"][-1][1].startswith("/standby?player=" + ALICE))
        # /pull and /cancel without a bot go to the bot whose status shows the hold
        s, r = call(self.port, "POST", "/pull", {}, token)
        self.assertEqual((s, r), (202, {"result": "queued", "place": 1}))
        self.assertTrue([c for c in Fake.calls if c[0] == "POST"][-1][1].startswith("/pull?player=" + ALICE))
        s, r = call(self.port, "POST", "/cancel", {}, token)
        self.assertEqual((s, r), (200, {"result": "cancelled"}))
        posted = [c for c in Fake.calls if c[0] == "POST"][-1][1]
        self.assertEqual(posted, f"/cancel?player={ALICE}&name=Alice")
        self.assertNotIn(ALICE, self.hub.holds)
        s, _ = call(self.port, "POST", "/standby", {"bot": "puller1", "label": "a b"}, token)
        self.assertEqual(s, 400)
        s, r = call(self.port, "POST", "/arm", {"label": "nowhere"}, token)
        self.assertEqual(s, 404)

    def test_browsers_are_refused(self):
        token = self.login()[1]["token"]
        for h in [{"Origin": "https://evil.example"}, {"Sec-Fetch-Site": "cross-site"},
                  {"sec-fetch-mode": "cors"}]:
            for method, path in [("GET", "/status"), ("POST", "/pull"), ("POST", "/auth/start")]:
                s, _, body = raw_response(self.port, method, path,
                                                {**h, "Authorization": f"Bearer {token}"})
                self.assertEqual((s, body), (403, b""), (h, path))
        s, _, body = raw_response(self.port, "OPTIONS", "/pull")
        self.assertEqual((s, body), (403, b""))

    def test_every_answer_has_the_safe_headers(self):
        for method, path in [("GET", "/nope"), ("GET", "/status"), ("POST", "/auth/start")]:
            _, headers, _ = raw_response(self.port, method, path)
            self.assertEqual(headers.get("Content-Type"), "application/json")
            self.assertEqual(headers.get("Cache-Control"), "no-store")
            self.assertEqual(headers.get("X-Content-Type-Options"), "nosniff")

    def test_connections_per_ip_are_capped(self):
        srv = hub.Server.__new__(hub.Server)
        srv.per_ip, srv.per_ip_lock = {}, threading.Lock()
        self.assertIsNone(srv._ip_key(("127.0.0.1", 1)))
        key = srv._ip_key(("100.64.0.9", 1))
        self.assertEqual(key, "100.64.0.9")
        srv.per_ip[key] = hub.MAX_PER_IP
        shut = []
        srv.shutdown_request = shut.append
        srv.process_request("sock", ("100.64.0.9", 1))
        self.assertEqual(shut, ["sock"])
        srv._ip_release(key)
        self.assertEqual(srv.per_ip[key], hub.MAX_PER_IP - 1)

    def test_nested_json_and_early_timeouts_never_crash(self):
        # a nested, cut-off body is a bad body
        import socket as so
        c = so.create_connection(("127.0.0.1", self.port))
        body = b"[" * 1000
        c.sendall(b"POST /auth/start HTTP/1.1\r\nContent-Length: %d\r\n\r\n" % len(body) + body)
        c.settimeout(3)
        self.assertTrue(c.recv(100).startswith(b"HTTP/1.1 400"))
        c.close()
        # logging a request that never sent its request line
        h = hub.Handler.__new__(hub.Handler)
        h.client_address = ("127.0.0.1", 1)
        h.log_message("Request timed out: %r", None)
        # a bot's answer nested too deep reads as no answer
        deep = self.hub.open
        try:
            self.hub.open = lambda *a, **k: _Body(b"[" * 100000)
            self.assertEqual(self.hub.peer(self.hub.peers["puller1"], "GET", "/info", {}), (None, None))
        finally:
            self.hub.open = deep

    def test_malformed_requests_get_json(self):
        import socket as so
        for req in [b"GET / HTTP/9.9\r\n\r\n", b"GET /pearls\r\n\r\n", b"BREW /pull HTTP/1.1\r\n\r\n",
                    b"GET / HTTP/1.1\r\nX: " + b"a" * 70000 + b"\r\n\r\n"]:
            c = so.create_connection(("127.0.0.1", self.port))
            c.settimeout(3)
            c.sendall(req)
            data = b""
            try:
                while True:
                    x = c.recv(65536)
                    if not x:
                        break
                    data += x
            except (so.timeout, ConnectionResetError):
                pass
            c.close()
            head, _, body = data.partition(b"\r\n\r\n")
            self.assertIn(b"Content-Type: application/json", head, req[:20])
            self.assertEqual(json.loads(body)["result"], "failed")

    def test_config_of_the_wrong_shape_is_refused(self):
        good = {"name": "a", "url": "http://127.0.0.1:1", "password": PW}
        for cfg in [[], {"bind": 5, "peers": [good]}, {"bind": "127.0.0.1:1", "peers": [1]},
                    {"bind": "127.0.0.1:1", "peers": [dict(good, name=5)]},
                    {"bind": "127.0.0.1:1", "peers": [dict(good, password=["x" * 20])]}]:
            with self.assertRaises(ValueError, msg=cfg):
                hub.check_config(cfg)
        hub.check_config({"bind": "127.0.0.1:1", "peers": [good]})

    def test_rate_limit(self):
        lim = hub.Limiter()
        self.assertTrue(all(lim.allow("auth", "ip", 0) for _ in range(10)))
        self.assertFalse(lim.allow("auth", "ip", 1))
        self.assertTrue(lim.allow("auth", "ip", 61))


if __name__ == "__main__":
    unittest.main()
