#!/usr/bin/env python3
"""Dripleaf hub: one API for players across many pearl pullers.

Players log in with their Minecraft account (Mojang session check, the
same check a server does), then list their pearls on every bot, pull, arm
a pull, hold a bot on standby, cancel, and read the state. The hub talks to each bot's `peer` listener
over Tailscale. Players never get coordinates: bots send labels only and
the hub passes on only known fields.

Run: dripleaf_hub.py /etc/dripleaf/hub.json
Config:
  {"bind": "127.0.0.1:8098",
   "peers": [{"name": "puller1", "url": "http://100.64.1.2:8097",
              "password": "..."}]}
`bind` must be loopback or a Tailscale address. Give players HTTPS with
`tailscale funnel 8098` (or `tailscale serve` for the tailnet only).
Standard library only. No browser may call it: any request with an Origin
or Sec-Fetch-* header gets 403.

Login: POST /auth/start {"name"?} -> {"nonce": 32 hex}; the client joins
with serverId = mc_hex_digest(sha1("dripleaf-hub|" + nonce)) (Java's
BigInteger(digest).toString(16)); POST /auth/finish {"name", "nonce"}. The
hub never picks the server id, so it can't hand a client a real server's
handshake to relay.
"""

import base64
import hashlib
import ipaddress
import json
import re
import secrets
import socket
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SESSION_SERVER = "https://sessionserver.mojang.com/session/minecraft/hasJoined"
CHALLENGE_TTL = 60
TOKEN_TTL = 3600
MAX_BODY = 1024
MAX_CHALLENGES = 4096
MAX_TOKENS = 16384
MAX_CONNECTIONS = 32
# connections at once from one non-loopback address (behind tailscale
# serve/funnel every connection comes from loopback: only the total counts)
MAX_PER_IP = 8
# how long the hub remembers which bot holds a player's arm or standby
HOLD_MEMORY = 15 * 60
HOLD_KINDS = ("arm", "standby")
HELD_STATES = ("queued", "walking", "ready")
RESULTS = ("queued", "armed", "standby", "extended", "cancelled", "failed")
ACTIONS = ("pull", "arm", "standby", "cancel")
ROUTES = frozenset({("GET", "/pearls"), ("GET", "/status")} | {("POST", "/" + a) for a in ACTIONS})
PEER_TIMEOUT = 3
READ_TIMEOUT = 5
# a whole request, slow senders included, then the socket is closed
REQUEST_DEADLINE = 20
NAME = re.compile(r"[A-Za-z0-9_]{1,16}")
NONCE = re.compile(r"[0-9a-f]{32}")
LABEL = re.compile(r"[A-Za-z0-9_-]{1,32}")
PEER_NAME = re.compile(r"[A-Za-z0-9_.-]{1,32}")
STATES = {"queued", "walking", "ready", "pulling", "pulled", "failed", "expired"}
# requests per window per key: (count, seconds)
LIMITS = {"auth": (10, 60), "auth_all": (600, 60), "act": (6, 60), "read": (120, 60)}


def mc_hex_digest(data):
    """sha1 as Minecraft prints a server id: Java's
    new BigInteger(digest).toString(16) (signed, no leading zeros)."""
    n = int.from_bytes(hashlib.sha1(data).digest(), "big", signed=True)
    return format(n, "x") if n >= 0 else "-" + format(-n, "x")


def server_id_for(nonce):
    """The serverId both the client and the hub derive from a login nonce."""
    return mc_hex_digest(("dripleaf-hub|" + nonce).encode())


def from_browser(headers):
    """A web page's request (CSRF, DNS rebinding): browsers always send
    Origin or Sec-Fetch-* on those."""
    return headers.get("Origin") is not None or any(k.lower().startswith("sec-fetch-") for k in headers)


def tailnet_or_loopback(host):
    try:
        ip = ipaddress.ip_address(host.strip("[]"))
    except ValueError:
        return False
    return ip.is_loopback or ip in ipaddress.ip_network("100.64.0.0/10") or \
        ip in ipaddress.ip_network("fd7a:115c:a1e0::/48")


def check_config(cfg):
    if not isinstance(cfg, dict) or not isinstance(cfg.get("bind", ""), str):
        raise ValueError("bind: loopback or Tailscale address:port")
    host, _, port = cfg.get("bind", "").rpartition(":")
    if not port.isdigit() or not tailnet_or_loopback(host):
        raise ValueError("bind: loopback or Tailscale address:port")
    peers = cfg.get("peers")
    if not isinstance(peers, list) or not peers:
        raise ValueError("peers: at least one")
    names = set()
    for p in peers:
        if not isinstance(p, dict):
            raise ValueError("peers: each one {name, url, password}")
        name, url, pw = p.get("name", ""), p.get("url", ""), p.get("password", "")
        if not all(isinstance(v, str) for v in (name, url, pw)):
            raise ValueError(f"peer {name!r}: name, url and password are text")
        if not PEER_NAME.fullmatch(name) or name in names:
            raise ValueError(f"peer name {name!r}: 1-32 of A-Z a-z 0-9 _ . -, unique")
        names.add(name)
        u = urllib.parse.urlsplit(url)
        if u.scheme != "http" or not u.hostname or not tailnet_or_loopback(u.hostname):
            raise ValueError(f"peer {name}: url must be http:// to a Tailscale or loopback address")
        if len(pw) < 16:
            raise ValueError(f"peer {name}: password under 16 characters")


class Limiter:
    """Fixed-window counters, bounded."""

    def __init__(self, cap=65536):
        self.lock = threading.Lock()
        self.hits = {}
        self.cap = cap
        self.pruned = 0

    def allow(self, kind, key, now):
        count, window = LIMITS[kind]
        k = (kind, key)
        with self.lock:
            if len(self.hits) > self.cap // 2 and now - self.pruned >= 10:
                self.pruned = now
                self.hits = {x: v for x, v in self.hits.items() if now - v[0] < LIMITS[x[0]][1]}
            start, n = self.hits.get(k, (now, 0))
            if now - start >= window:
                start, n = now, 0
            if n >= count:
                return False
            if k not in self.hits and len(self.hits) >= self.cap:
                self.hits = {x: v for x, v in self.hits.items() if now - v[0] < LIMITS[x[0]][1]}
                if len(self.hits) >= self.cap:
                    return False
            self.hits[k] = (start, n + 1)
            return True


class Hub:
    def __init__(self, cfg, session_server=SESSION_SERVER, opener=None):
        check_config(cfg)
        self.peers = {p["name"]: p for p in cfg["peers"]}
        self.session_server = session_server
        self.open = opener or urllib.request.build_opener(NoRedirect).open
        self.lock = threading.Lock()
        self.challenges = {}  # nonce -> (name or None, expiry)
        self.tokens = {}  # sha256(token) -> (uuid, name, expiry)
        self.holds = {}  # player uuid -> (bot, expiry): who got their arm or standby
        self.limiter = Limiter()
        # two calls per bot at once, so one slow bot doesn't hold up the rest
        self.pool = ThreadPoolExecutor(max_workers=min(64, 2 * len(self.peers) + 2))

    # --- auth ---

    def _expire(self, now):
        self.challenges = {k: v for k, v in self.challenges.items() if v[1] > now}
        self.tokens = {k: v for k, v in self.tokens.items() if v[2] > now}
        self.holds = {k: v for k, v in self.holds.items() if v[1] > now}

    def start(self, name, now):
        """A one-use nonce for 60 s, bound to `name` if one is given."""
        if name is not None and (not isinstance(name, str) or not NAME.fullmatch(name)):
            return 400, {"result": "failed", "reason": "bad name"}
        nonce = secrets.token_hex(16)
        with self.lock:
            if len(self.challenges) >= MAX_CHALLENGES:
                self._expire(now)
            if len(self.challenges) >= MAX_CHALLENGES:
                return 503, {"result": "failed", "reason": "busy"}
            self.challenges[nonce] = (name, now + CHALLENGE_TTL)
        return 200, {"nonce": nonce}

    def finish(self, name, nonce, now):
        if not isinstance(name, str) or not NAME.fullmatch(name) or \
                not isinstance(nonce, str) or not NONCE.fullmatch(nonce):
            return 400, {"result": "failed", "reason": "bad request"}
        with self.lock:
            # one try per nonce
            c = self.challenges.pop(nonce, None)
        if not c or (c[0] is not None and c[0] != name) or c[1] <= now:
            return 401, {"result": "failed", "reason": "no such challenge"}
        query = urllib.parse.urlencode({"username": name, "serverId": server_id_for(nonce)})
        try:
            with self.open(f"{self.session_server}?{query}", timeout=5) as r:
                body = r.read(4096) if r.status == 200 else b""
        except (urllib.error.URLError, OSError, ValueError):
            return 502, {"result": "failed", "reason": "session server unreachable"}
        try:
            profile = json.loads(body) if body else None
            uuid = profile["id"]
            if not re.fullmatch(r"[0-9a-f]{32}", uuid) or profile["name"].lower() != name.lower():
                raise ValueError
        except (ValueError, KeyError, TypeError, AttributeError):
            return 401, {"result": "failed", "reason": "not verified by Mojang"}
        uuid = f"{uuid[:8]}-{uuid[8:12]}-{uuid[12:16]}-{uuid[16:20]}-{uuid[20:]}"
        token = secrets.token_urlsafe(32)
        with self.lock:
            if len(self.tokens) >= MAX_TOKENS:
                self._expire(now)
            if len(self.tokens) >= MAX_TOKENS:
                return 503, {"result": "failed", "reason": "busy"}
            self.tokens[hashlib.sha256(token.encode()).digest()] = (uuid, profile["name"], now + TOKEN_TTL)
        return 200, {"token": token, "uuid": uuid, "expires_in": TOKEN_TTL}

    def player(self, header, now):
        if not header or not header.startswith("Bearer "):
            return None
        key = hashlib.sha256(header[7:].strip().encode()).digest()
        with self.lock:
            t = self.tokens.get(key)
        # dict lookup by hash: no timing on the token itself
        return t if t and t[2] > now else None

    # --- peers ---

    def peer(self, p, method, path, params):
        q = urllib.parse.urlencode(params)
        req = urllib.request.Request(f"{p['url']}{path}?{q}", method=method, data=b"" if method == "POST" else None)
        cred = base64.b64encode(f"peer:{p['password']}".encode()).decode()
        req.add_header("Authorization", f"Basic {cred}")
        # a deeply nested answer raises RecursionError, not ValueError
        try:
            with self.open(req, timeout=PEER_TIMEOUT) as r:
                return r.status, json.loads(r.read(65536) or b"null")
        except urllib.error.HTTPError as e:
            try:
                return e.code, json.loads(e.read(4096) or b"null")
            except (ValueError, RecursionError, OSError):
                return e.code, None
        except (urllib.error.URLError, OSError, ValueError, RecursionError):
            return None, None

    def pearls(self, uuid):
        peers = list(self.peers.values())
        infos = [self.pool.submit(self.peer, p, "GET", "/info", {}) for p in peers]
        mines = [self.pool.submit(self.peer, p, "GET", "/chambers", {"player": uuid}) for p in peers]

        def one(p, info_f, mine_f):
            s1, info = info_f.result()
            s2, mine = mine_f.result()
            if s1 != 200 or s2 != 200 or not isinstance(mine, list) or not isinstance(info, dict):
                return None
            return [{
                "bot": p["name"],
                "server": str(info.get("server", ""))[:128],
                "label": c.get("label") if isinstance(c.get("label"), str) else None,
                "seen_at": c.get("seen_at") if isinstance(c.get("seen_at"), int) else None,
                "online": bool(info.get("connected")) and not info.get("attached"),
            } for c in mine if isinstance(c, dict)]
        out, bad = [], 0
        for r in map(one, peers, infos, mines):
            if r is None:
                bad += 1
            else:
                out += r
        return 200, {"pearls": out, "unreachable": bad}

    def status(self, uuid):
        def one(p):
            s, st = self.peer(p, "GET", "/status", {"player": uuid})
            if s != 200 or not isinstance(st, dict):
                return False
            pull = st.get("pull")
            if not isinstance(pull, dict) or pull.get("state") not in STATES:
                return None
            return {
                "bot": p["name"],
                "kind": pull["kind"] if pull.get("kind") in HOLD_KINDS else "pull",
                "label": pull.get("label") if isinstance(pull.get("label"), str) else None,
                "state": pull["state"],
                "reason": pull.get("reason") if isinstance(pull.get("reason"), str) else None,
                "expires_in": pull.get("expires_in") if isinstance(pull.get("expires_in"), int) else None,
                "updated": pull.get("updated") if isinstance(pull.get("updated"), int) else None,
            }
        rs = list(self.pool.map(one, self.peers.values()))
        return 200, {"pulls": [r for r in rs if r], "unreachable": rs.count(False)}

    def held_bot(self, uuid, now):
        """The bot holding the player's armed pull or standby: whichever bot
        says so in /status, else the one the hub last gave it to."""
        def one(p):
            s, st = self.peer(p, "GET", "/status", {"player": uuid})
            pull = st.get("pull") if s == 200 and isinstance(st, dict) else None
            return isinstance(pull, dict) and pull.get("kind") in HOLD_KINDS and pull.get("state") in HELD_STATES
        names = list(self.peers)
        for name, holds in zip(names, self.pool.map(one, self.peers.values())):
            if holds:
                return name
        with self.lock:
            h = self.holds.get(uuid)
        return h[0] if h and h[1] > now and h[0] in self.peers else None

    def bot_for_label(self, uuid, label):
        """The one bot with a chamber of the player's under `label` (any
        chamber without a label). (bot, None) or (None, error reply)."""
        _, r = self.pearls(uuid)
        bots = {c["bot"] for c in r["pearls"] if label is None or c["label"] == label}
        if len(bots) == 1:
            return bots.pop(), None
        if not bots:
            return None, (404, {"result": "failed", "reason": "no such bot"})
        return None, (409, {"result": "failed", "reason": "say which bot"})

    def remember(self, uuid, bot, now):
        with self.lock:
            if bot is None:
                self.holds.pop(uuid, None)
                return
            if uuid not in self.holds and len(self.holds) >= MAX_TOKENS:
                self._expire(now)
            if uuid in self.holds or len(self.holds) < MAX_TOKENS:
                self.holds[uuid] = (bot, now + HOLD_MEMORY)

    def act(self, who, body, action, now=None):
        """POST /pull, /arm, /standby or /cancel on one bot: the one named,
        else for /pull and /cancel the one holding the player's arm or
        standby, else the one with the chamber of that label."""
        now = time.time() if now is None else now
        bot, label = body.get("bot"), body.get("label")
        if label is not None and (not isinstance(label, str) or not LABEL.fullmatch(label)):
            return 400, {"result": "failed", "reason": "bad label"}
        if bot is not None and (not isinstance(bot, str) or bot not in self.peers):
            return 404, {"result": "failed", "reason": "no such bot"}
        if bot is None and action in ("pull", "cancel"):
            bot = self.held_bot(who[0], now)
        if bot is None:
            if action == "cancel":
                return 409, {"result": "failed", "reason": "nothing to cancel"}
            bot, err = self.bot_for_label(who[0], label)
            if err:
                return err
        params = {"player": who[0], "name": who[1]}
        if label and action != "cancel":
            params["label"] = label
        s, r = self.peer(self.peers[bot], "POST", "/" + action, params)
        if s is None:
            return 502, {"result": "failed", "reason": "bot unreachable"}
        r = r if isinstance(r, dict) else {}
        out = {"result": r.get("result") if r.get("result") in RESULTS else "failed"}
        if isinstance(r.get("place"), int):
            out["place"] = r["place"]
        if isinstance(r.get("reason"), str):
            out["reason"] = r["reason"][:200]
        if isinstance(r.get("expires_in"), int):
            out["expires_in"] = r["expires_in"]
        elif s == 202 and out["result"] in ("armed", "standby"):
            out["expires_in"] = 120
        if s == 202 and out["result"] in ("armed", "standby", "extended"):
            self.remember(who[0], bot, now)
        elif s == 200 and out["result"] == "cancelled":
            self.remember(who[0], None, now)
        return (s if 200 <= s < 500 or s == 503 else 502), out


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None


class Handler(BaseHTTPRequestHandler):
    server_version = "dripleaf-hub"
    sys_version = ""
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        # path only: never query strings or headers (tokens); a timeout
        # before the request line leaves no command or path
        path = (getattr(self, "path", "") or "").split("?")[0][:64]
        line = f"{self.client()} {getattr(self, 'command', '') or '-'} {path}"
        sys.stderr.write("".join(c if c.isprintable() else "?" for c in line) + "\n")

    def client(self):
        ip = self.client_address[0]
        headers = getattr(self, "headers", None)
        fwd = headers.get("X-Forwarded-For") if headers else None
        # behind tailscale serve/funnel the connection comes from loopback
        if fwd and ipaddress.ip_address(ip).is_loopback:
            ip = fwd.split(",")[-1].strip()[:64]
        return ip

    def reply(self, status, obj):
        data = b"" if obj is None else json.dumps(obj, separators=(",", ":")).encode()
        # never an HTTP/0.9 answer (a bare body, no status or headers): a
        # request line without a version, or a bad one on Python 3.8
        self.request_version = "HTTP/1.0"
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(data)
        self.close_connection = True

    def send_error(self, code, message=None, explain=None):
        # a malformed request (bad request line, headers too long, unknown
        # method) gets JSON with the usual headers too, never an HTML page
        self.reply(code, {"result": "failed", "reason": "bad request"})

    def body(self):
        if self.headers.get("Transfer-Encoding"):
            return None
        try:
            n = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            return None
        if not 0 <= n <= MAX_BODY:
            return None
        # deep nesting raises RecursionError (Python 3.8: well within MAX_BODY)
        try:
            v = json.loads(self.rfile.read(n) or b"{}")
        except (ValueError, RecursionError):
            return None
        return v if isinstance(v, dict) else None

    def route(self, method):
        hub, now = self.server.hub, time.time()
        if from_browser(self.headers):
            return self.reply(403, None)
        path = self.path.split("?")[0]
        ip = self.client()
        if method == "POST" and path in ("/auth/start", "/auth/finish"):
            if not hub.limiter.allow("auth", ip, now) or not hub.limiter.allow("auth_all", "*", now):
                return self.reply(429, {"result": "failed", "reason": "slow down"})
            b = self.body()
            if b is None:
                return self.reply(400, {"result": "failed", "reason": "bad body"})
            if path == "/auth/start":
                return self.reply(*hub.start(b.get("name"), now))
            return self.reply(*hub.finish(b.get("name"), b.get("nonce"), now))
        if (method, path) not in ROUTES:
            return self.reply(404, {"result": "failed", "reason": "not found"})
        if not hub.limiter.allow("read", ip, now):
            return self.reply(429, {"result": "failed", "reason": "slow down"})
        who = hub.player(self.headers.get("Authorization"), now)
        if not who:
            return self.reply(401, {"result": "failed", "reason": "log in again"})
        uuid = who[0]
        if method == "GET":
            return self.reply(*(hub.pearls(uuid) if path == "/pearls" else hub.status(uuid)))
        if not hub.limiter.allow("act", uuid, now):
            return self.reply(429, {"result": "failed", "reason": "slow down"})
        b = self.body()
        if b is None:
            return self.reply(400, {"result": "failed", "reason": "bad body"})
        return self.reply(*hub.act(who, b, path[1:], now))

    def do_GET(self):
        self.route("GET")

    def do_POST(self):
        self.route("POST")

    def do_OPTIONS(self):
        # a CORS preflight: never allowed
        self.reply(403, None)


class Server(ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 64

    def __init__(self, addr, hub):
        self.hub = hub
        self.slots = threading.BoundedSemaphore(MAX_CONNECTIONS)
        self.per_ip = {}
        self.per_ip_lock = threading.Lock()
        # request socket -> when it gets cut, watched by one thread
        self.deadlines = {}
        self.deadlines_lock = threading.Lock()
        super().__init__(addr, Handler)
        threading.Thread(target=self._reaper, daemon=True).start()

    def _ip_key(self, client_address):
        try:
            loopback = ipaddress.ip_address(client_address[0]).is_loopback
        except ValueError:
            loopback = False
        return None if loopback else client_address[0]

    def _ip_release(self, key):
        if key is None:
            return
        with self.per_ip_lock:
            n = self.per_ip.get(key, 1) - 1
            if n > 0:
                self.per_ip[key] = n
            else:
                self.per_ip.pop(key, None)

    def process_request(self, request, client_address):
        key = self._ip_key(client_address)
        if key is not None:
            with self.per_ip_lock:
                if self.per_ip.get(key, 0) >= MAX_PER_IP:
                    self.shutdown_request(request)
                    return
                self.per_ip[key] = self.per_ip.get(key, 0) + 1
        if not self.slots.acquire(blocking=False):
            self._ip_release(key)
            self.shutdown_request(request)
            return
        request.settimeout(READ_TIMEOUT)
        super().process_request(request, client_address)

    def process_request_thread(self, request, client_address):
        # a client sending a byte every few seconds would keep a slot forever
        with self.deadlines_lock:
            self.deadlines[request] = time.monotonic() + REQUEST_DEADLINE
        try:
            super().process_request_thread(request, client_address)
        finally:
            with self.deadlines_lock:
                self.deadlines.pop(request, None)
            self.slots.release()
            self._ip_release(self._ip_key(client_address))

    def _reaper(self):
        """Cut requests past their deadline (one thread, not one per request)."""
        while True:
            time.sleep(0.25)
            now = time.monotonic()
            with self.deadlines_lock:
                late = [r for r, t in self.deadlines.items() if t <= now]
            for request in late:
                try:
                    request.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: dripleaf_hub.py /etc/dripleaf/hub.json")
    with open(sys.argv[1]) as f:
        cfg = json.load(f)
    try:
        hub = Hub(cfg)
    except ValueError as e:
        sys.exit(f"hub.json: {e}")
    host, _, port = cfg["bind"].rpartition(":")
    srv = Server((host.strip("[]"), int(port)), hub)
    print(f"hub on {cfg['bind']}, {len(hub.peers)} bots", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
