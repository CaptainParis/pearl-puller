# pearl_puller API

HTTP API, hub and webhooks for [pearl_puller](README.md).

## HTTP API

Off by default. With `api.enabled` the bot listens on `api.bind` (localhost by default; it
may be empty if `api.peer_bind` is set). It refuses to start without users or with an empty
password. Log in with HTTP Basic auth: your
UUID (or your name while you're in the tab list) and the password from `api.users`. The
whitelist still applies. The API is another way to queue a pull, with the same ownership
checks, queue and safety rules as a whisper.

```sh
# pull (optionally by label); waits for the result
curl -u Notch:password -X POST 'http://127.0.0.1:8095/pull?label=base'
# 200 {"result":"pulled"} or 409 {"result":"failed","reason":"owner_left","message":"you left"}
# don't wait: 202 {"result":"queued","place":1}, then poll /status
curl -u Notch:password -X POST 'http://127.0.0.1:8095/pull?label=base&wait=0'
# armed pull: works while you're offline; the bot waits at the chamber and
# pulls on the first tick your pearl is back after you join; 120 s
curl -u Notch:password -X POST 'http://127.0.0.1:8095/arm?label=base'
# 202 {"result":"armed","place":1}
# standby: the bot walks to the chamber and holds there for 120 s without
# pulling, even while you're online; a /pull then pulls at once
curl -u Notch:password -X POST 'http://127.0.0.1:8095/standby?label=base'
# 202 {"result":"standby","place":1}
# cancel your armed pull or standby (only before it has started clicking)
curl -u Notch:password -X POST http://127.0.0.1:8095/cancel
# {"result":"cancelled"}; 409 {"result":"failed","reason":"nothing_to_cancel","message":"nothing to cancel"}
curl -u Notch:password http://127.0.0.1:8095/status
# {"connected":true,"attached":false,"in_queue":false,"queue_len":0,"last_failure":null,
#  "last_failure_message":null,"pull":{"kind":"arm","label":"base","state":"ready",
#  "reason":null,"message":null,"expires_in":95,"updated":1796615000}}
curl -u Notch:password http://127.0.0.1:8095/chambers   # [{"label":"base","seen_at":1796610000}]
# detach the client attached to the bot (see Attach in the README)
curl -u Notch:password -X POST http://127.0.0.1:8095/detach
# {"result":"detached"}; 409 if nobody is attached, 404 if attach is off
```

Armed pulls and standbys both hold the bot at your chamber. At most two can wait at once
(queued or running). While yours is held and hasn't started clicking:

- Another `/arm` or `/standby` extends it to 120 s from now:
  `202 {"result":"extended","expires_in":120}`. There is no cooldown, but at most one
  extension every 10 s (`429`, reason `too_soon`). Nothing is held more
  than 15 minutes after it was first made (`409`, reason `hold_limit`).
- `/pull` (no label, or the same chamber's) pulls a standby straight away, with no cooldown
  and no "already queued". The reply is a normal pull reply.
- If you go offline during a standby, it becomes an armed pull: the bot pulls the moment
  you're back and your pearl is there. `/status` then says `"kind":"arm"`.
- `/cancel` ends it. `/status` shows `"state":"failed","reason":"cancelled"`.

If nothing happens before the time runs out, it ends as `"state":"expired"`, with reason
`expired` (an armed pull whose owner didn't come) or `standby_expired` (a standby nobody
fired). Each player may
make 12 pulls, arms, standbys and cancels a minute in all
(`429`, reason `slow_down`).

`pull.kind` in `/status` is `pull`, `arm` or `standby`. `pull.state` is `queued`, `walking`,
`ready` (at the chamber; an armed pull waits here), `pulling`, `pulled`, `failed` (with a
`reason`: `owner_offline`, `unreachable`, `pearl_missing`, `disconnected`, `flipped`,
`no_change`, `stuck`, `combat`, `owner_left`, `attached`, `cancelled`) or `expired`.
`message` is the reason in words. `last_failure` and `last_failure_message` are the player's
last failed pull.

A `reason` is always a stable key (a failed pull, a refusal or an error) and `message` is
the same in words. Refusal keys: `not_online`, `no_chamber`, `other_world`,
`already_queued`, `queue_full`, `too_many_holds`, `too_soon`, `hold_limit`, `busy`. Request
errors: `bad_request`, `bad_label`, `bad_name`, `bad_text`, `slow_down`, `not_whitelisted`,
`admin_cannot_pull`, `nothing_to_cancel`, `not_attached`, `attach_off`, `bot_offline`,
`job_dropped`, `timeout`. A failed pull is `409`.

Players and peers never get coordinates. Chambers are labels only. Only the admin login sees
positions.

With `api.admin_password` set, the user name `admin` with that password is the admin login
(the [admin screen](README.md#the-admin-screen) uses it). It sees the whole bot and never pulls,
arms, holds or cancels (403). A player named `admin` logs in with their UUID. The API can run
with only an admin and no `users`.

```sh
curl -u admin:password http://127.0.0.1:8095/status
# {"admin":true,"connected":true,"online_since":1796615000,"username":"PearlBot",
#  "attached":false,"busy":false,"running":null,"queue_len":0,
#  "server_queue":null,"queue_server":false,"chambers":3,
#  "pearls":16,"food":16,"health":20.0,"hunger":20,"position":[11,-49,3],
#  "home":[11,-49,3],"pulls_done":4,"pulls_failed":1,
#  "last_pull":{"player":"Notch","result":"failed","reason":"pearl_missing","message":"pearl gone","time":1796615074}}
curl -u admin:password http://127.0.0.1:8095/chambers   # every chamber
curl -u admin:password 'http://127.0.0.1:8095/chat?after=0'   # chat seen, {"lines":[{seq,time,text}],"last":N}
curl -u admin:password --data-binary '/msg Alice hi' http://127.0.0.1:8095/chat   # say it as the bot
```

`server_queue` is `{"position":42,"eta_s":3600,"queued_s":900}` while the server holds the
bot in a queue (2b2t's "Position in queue"), else `null`. `queue_server` says the server
queued the bot at some point since the program started, so a restart would cost the wait
again.

Errors:

- 401: bad or missing login
- 403: not whitelisted
- 404: no such chamber
- 409: already queued or running, not online, or the pull ran and failed
- 429: a hold extended too soon, or too many failed logins (5 less than 30 s apart lock that
  IP out for 30 s; a good login doesn't reset the count)
- 503: queue full, too many armed pulls, or busy (someone is attached, or the bot is offline)
- 504: the job didn't report back in time

Requests are capped: 8 KiB of headers, 1 KiB of body, 10 s to send them, 16 connections at a
time, 8 from one address.

**No browser may use the API.** A request with an `Origin` header or any `Sec-Fetch-*`
header gets a bare 403 before its login is checked, so a web page you visit can't make your
browser pull, arm or cancel through the bot (no cross-site requests, no DNS rebinding).
curl, scripts, the client mod and the hub don't send those headers. Every answer is JSON, errors
too (`{"result":"failed","reason":"unauthorized","message":"Unauthorized"}` for a bare 401),
with `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.

**Basic auth sends the password in plaintext.** `api.bind` must be loopback or a Tailscale
address. `"allow_public_bind": true` lifts that, only for a TLS reverse proxy in front of
it. Behind a reverse proxy every client shares the proxy's IP, so the failed-login lockout
locks them all out together.


## Hub

The hub puts many bots behind one endpoint.

Run `sudo dripleaf-setup --hub` on each VPS (Tailscale must be up). Every bot gets a second
listener, `api.peer_bind`, on the VPS's Tailscale address (100.x; the config refuses any
other) with a random `api.peer_password`. That listener takes only the `peer` login, and the
`peer` login works nowhere else. The command writes `/opt/dripleaf/hub-peers.json`. It is
secret; copy it over SSH only.

On the VPS that runs the hub, run `sudo dripleaf-setup --hub --peers other-vps.json`. That
VPS needs no bots of its own, and needs systemd 247 or newer. Peers are named `HOST.BOT`,
with the host part shortened to keep the name within 32 characters.

The hub (`vps/dripleaf_hub.py`, standard library, `dripleaf-hub.service`) runs as its own
throwaway user (`DynamicUser`, config passed by systemd, the bots' folder hidden) and
listens on 127.0.0.1:8098. Give players HTTPS with `sudo tailscale funnel --bg 8098`.

Players log in with their Minecraft account, the same check a server does:

```sh
POST /auth/start  {"name":"Notch"}                 # {"nonce":"<32 hex>"}, one use, 60 s
# client: serverId = mcHexDigest(sha1("dripleaf-hub|" + nonce)), then a
# Mojang session join with that serverId (the token stays with Mojang)
POST /auth/finish {"name":"Notch","nonce":...}     # {"token":...,"uuid":...,"expires_in":3600}
GET  /pearls   Authorization: Bearer TOKEN   # {"pearls":[{bot,server,label,seen_at,online}],"unreachable":0}
POST /pull     {"bot":"vps1.zenbot","label":"base"}   # 202 {"result":"queued","place":1}
POST /arm      {"bot":"vps1.zenbot","label":"base"}   # 202 {"result":"armed","place":1,"expires_in":120}
POST /standby  {"bot":"vps1.zenbot","label":"base"}   # 202 {"result":"standby","place":1,"expires_in":120}
POST /cancel   {}                                     # 200 {"result":"cancelled"}
GET  /status   # {"pulls":[{bot,kind,label,state,reason,expires_in,updated}]}
```

`mcHexDigest` is how Minecraft prints a server id: the SHA-1 read as a signed number in hex
(Java's `new BigInteger(digest).toString(16)`, a `-` in front when negative, no leading
zeros). The hub never picks the server id itself, so a hub run by someone else can't hand
your client a real server's login to pass on. `name` in `/auth/start` is optional. If given,
the nonce works only for that name.

`bot` may be left out. `/pull` and `/cancel` then go to the bot holding your armed pull or
standby (as its `/status` says). Otherwise the request goes to the one bot with a chamber of
yours by that label (409 `say which bot` if several have one). Extending, firing and
cancelling work through the hub as described under [HTTP API](#http-api).

The hub:

- passes on only these fields, never coordinates;
- keeps only token hashes and logs paths without queries;
- rate-limits per IP (logins 10/min, reads 120/min, logins 600/min in all) and per player
  (pulls, arms, standbys and cancels 6/min);
- caps connections (32 in all, 8 from one non-loopback address);
- closes any request still open after 20 s;
- refuses browsers (any `Origin` or `Sec-Fetch-*` header: 403) like the bot.

Peer API (what the hub calls; `peer` login, peer listener only): `GET /info`,
`GET /status?player=UUID`, `GET /chambers?player=UUID`, `POST /pull?player=UUID&label=L`,
`POST /arm?player=UUID&name=NAME&label=L`, `POST /standby?player=UUID&name=NAME&label=L`,
`POST /cancel?player=UUID`. The whitelist still applies. Requests answer at once (202).

## Webhooks

With a `webhooks` list the bot POSTs a JSON message to each URL when something happens:

```json
"webhooks": [
  { "url": "https://discord.com/api/webhooks/...", "format": "discord",
    "events": ["pull_done", "pull_failed", "attached"] },
  { "url": "http://127.0.0.1:8096/hook" }
]
```

- `url`: `https://`, or `http://` to a loopback address only. Treat a Discord webhook URL as
  a password; the bot never logs it.
- `format`: `json` (default) sends the event itself. `discord` sends a Discord message that
  can't ping anyone (`allowed_mentions` is empty and markdown in names and labels is
  escaped).
- `events`: which events to send. Empty or missing means all of them.
- `coords`: `true` adds chamber coordinates. Off by default, because a leaked webhook would
  leak your stash.

| Event | Fields |
|---|---|
| `connected` | `bot` |
| `disconnected` | `bot`, `reason` |
| `pull_queued` | `player`, `uuid`, `place` (1 is next), `via` (`whisper`, `public_chat` or `api`) |
| `pull_done` | `player`, `uuid`, `trapdoor` |
| `pull_failed` | `player`, `uuid`, `trapdoor`, `reason` (a key like `owner_left`), `message` (the reason in words) |
| `chamber_added` | `owner`, `owner_name`, `trapdoor` |
| `chamber_forgotten` | `owner`, `trapdoor`, `label`, `why` (`forget`, `trapdoor_gone`, `pearl_gone`, `mixed_owners`) |
| `attached` | `player`, `uuid` |
| `detached` | |

Every JSON message also has `event` (the name above) and `time` (Unix seconds), for example
`{"event":"pull_done","player":"Notch","uuid":"...","trapdoor":[8,-60,0],"time":1796615074}`.
A pulled chamber sends `pull_done` only, not `chamber_forgotten` as well.

Sending never holds up the bot. Each URL gets its own queue of 64 events (new events are
dropped when it's full), and its events go out in order. A 429 is retried after its
`Retry-After` (at most 30 s), a 5xx or network error after 2 s, three tries in all. Any other
answer is final.
