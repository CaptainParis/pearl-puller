# pearl_puller API

HTTP API and webhooks for [pearl_puller](README.md).

## HTTP API

Off by default. With `api.enabled` the bot listens on `api.bind` (localhost by default; it
may be empty if `api.peer_bind` is set). It refuses to start with no login at all (no
`users`, admin or peer password) or with an empty user password. Log in with HTTP Basic
auth: your UUID (or your name while you're in the tab list) and the password from
`api.users`. The whitelist still applies. The API is another way to queue a pull, with the
same ownership checks, queue and safety rules as a whisper.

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
  `202 {"result":"extended","expires_in":120}`, at most once every 10 s (`429`, reason
  `too_soon`). Nothing is held more than 15 minutes after it was first made (`409`, reason
  `hold_limit`).
- `/pull` or a whispered `pull` (no label, or the same chamber's) pulls a standby straight
  away. The reply is a normal pull reply. A second `/pull`, or a `/pull` on an armed pull
  (which pulls by itself), is `409 already_queued`.
- If you go offline during a standby, it becomes an armed pull: the bot pulls the moment
  you're back and your pearl is there. `/status` then says `"kind":"arm"`.
- `/cancel` ends it. `/status` shows `"state":"failed","reason":"cancelled"`.

If nothing happens before the time runs out, it ends as `"state":"expired"`, with reason
`expired` (an armed pull whose owner didn't come) or `standby_expired` (a standby nobody
fired). Each player may make 12 pulls, arms, standbys and cancels a minute in all (`429`,
reason `slow_down`).

`pull.kind` in `/status` is `pull`, `arm` or `standby`. `pull.state` is `queued`, `walking`,
`ready` (at the chamber; an armed pull waits here), `pulling`, `pulled`, `failed` (with a
`reason`: `owner_offline`, `unreachable`, `pearl_missing`, `disconnected`, `flipped`,
`no_change`, `stuck`, `owner_left`, `attached`, `cancelled`) or `expired`.
`message` is the reason in words. `last_failure` and `last_failure_message` are the player's
last failed pull.

A `reason` is always a stable key (a failed pull, a refusal or an error) and `message` is
the same in words. Refusal keys: `not_online`, `no_chamber`, `other_world`,
`away`, `already_queued`, `queue_full`, `too_many_holds`, `too_soon`, `hold_limit`, `busy`. Request
errors: `bad_request`, `bad_label`, `bad_name`, `bad_text`, `slow_down`, `not_whitelisted`,
`admin_cannot_pull`, `nothing_to_cancel`, `not_attached`, `attach_off`, `bot_offline`, `chat_full`,
`job_dropped`, `timeout`. A failed pull is `409`.

Players and peers never get coordinates. Chambers are labels only. Only the admin login sees
positions.

With `api.admin_password` set, the user name `admin` with that password is the admin login.
It sees the whole bot and never pulls, arms, holds or cancels (403). A player named `admin`
logs in with their UUID. The API can run with only an admin and no `users`.

```sh
curl -u admin:password http://127.0.0.1:8095/status
# {"admin":true,"connected":true,"online_since":1796615000,"username":"PearlBot",
#  "attached":false,"busy":false,"running":null,"queue_len":0,
#  "server_queue":null,"queue_server":false,"chambers":3,
#  "pearls":16,"food":16,"health":20.0,"hunger":20,"position":[11,-49,3],
#  "home":[11,-49,3],"home_dimension":"minecraft:overworld","pulls_done":4,"pulls_failed":1,
#  "last_pull":{"player":"Notch","result":"failed","reason":"pearl_missing","message":"pearl gone","time":1796615074}}
curl -u admin:password http://127.0.0.1:8095/chambers   # every chamber
curl -u admin:password 'http://127.0.0.1:8095/chat?after=0'   # chat seen, {"lines":[{seq,time,text}],"last":N}
curl -u admin:password --data-binary '/msg Alice hi' http://127.0.0.1:8095/chat   # say it as the bot
curl -u admin:password -X POST http://127.0.0.1:8095/connect   # rejoin now, also after an autolog "never": {"result":"connecting"}; 409 already_online if online or joining
curl -u admin:password -X POST http://127.0.0.1:8095/disconnect   # save the chambers, leave and stay offline until /connect (also cancels a rejoin that is waiting): {"result":"disconnecting"}; 409 offline if offline with no rejoin waiting
curl -u admin:password --data-binary 'hogwarts' http://127.0.0.1:8095/base_name   # set the base name ("off" clears it): {"result":"set","base_name":...}; 400 bad_base_name, 500 save_failed
```

A line that starts with `/pp ` or the attach chat prefix (`!`) is a bot command, not chat: the
bot runs it as an owner and puts its answer in the chat log, so the panel console can say
`!name hogwarts` or `/pp status`. Any other line sent through `/chat` goes out like the bot's own: at once if the bot said nothing in
the last second, else in its turn. Chat is only kept for `GET /chat` while the admin login
is set up.

`server_queue` is `{"position":42,"eta_s":3600,"queued_s":900}` while the server holds the
bot in a queue (2b2t's "Position in queue"), else `null`. `queue_server` says the server
queued the bot at some point since the program started, so a restart would cost the wait
again.

Errors:

- 401: bad or missing login
- 403: not whitelisted, the admin tried to pull, or a browser
- 400: a malformed request (a second `Content-Length` header among them)
- 404: no such chamber. A `label` that names none of your chambers is always a 404
  (`no_chamber`, or `other_world` if your chambers are in another dimension): the API never
  pulls a different chamber than the one it was asked for, whatever `chat.unknown_label`
  says about chat
- 409: already queued or running, not online, or the pull ran and failed
- 429: a hold extended too soon, or too many failed logins (5 less than 30 s apart lock that
  IP out for 30 s; a good login doesn't reset the count). An IPv6 client counts as its /64
  network, here and in the 8 connections per address
- 503: queue full, too many armed pulls, or busy (someone is attached, or the bot is offline)
- 504: the job didn't report back in time

Requests are capped: 8 KiB of headers, 1 KiB of body, 10 s to send them and 10 s to take
the answer, 16 connections at a time, 8 from one address.

**No browser may use the API.** A request with an `Origin` header or any `Sec-Fetch-*`
header gets a bare 403 before its login is checked, so a web page you visit can't make your
browser pull, arm or cancel through the bot (no cross-site requests, no DNS rebinding).
curl, scripts and the client mod don't send those headers. Every answer is JSON, errors
too (`{"result":"failed","reason":"unauthorized","message":"Unauthorized"}` for a bare 401),
with `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.

**Basic auth sends the password in plaintext.** `api.bind` must be loopback or a Tailscale
address. `"allow_public_bind": true` lifts that, only for a TLS reverse proxy in front of
it. Behind a reverse proxy every client shares the proxy's IP, so the failed-login lockout
locks them all out together.

## Peer listener

With `api.peer_bind` set, the bot opens a second listener on a Tailscale address
(`100.64.0.0/10` or `fd7a:115c:a1e0::/48`; the config refuses any other) using
`api.peer_password` (at least 16 characters). That listener takes only the `peer` login,
and the `peer` login works nowhere else. Peer requests name the player by UUID:
`GET /info`, `GET /status?player=UUID`, `GET /chambers?player=UUID`, `POST /pull?player=UUID&label=L`,
`POST /arm?player=UUID&name=NAME&label=L`, `POST /standby?player=UUID&name=NAME&label=L` and
`POST /cancel?player=UUID`. The whitelist still applies, and peer requests answer at once
(202 for a pull, arm or standby).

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
  escaped), except as `mention` says.
- `mention` (`discord` only, empty by default): up to 5 role ids (`123456789012345678`),
  `<@user id>` or `<@&role id>`, separated by spaces. The message for an event listed in the
  config's `notify.events` starts with them and `allowed_mentions` lets only those ids
  through. `@everyone` and `@here` are refused. Nothing is pinged unless both are set.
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
| `spectator` | `player`, `uuid`, `joined` (`true` when it started watching the bot, `false` when it stopped) |
| `player_entered` | `player`, `uuid`, `position` (only with `coords`); needs `visual_range.enabled` |
| `player_left` | `player`, `uuid` |
| `auto_disconnect` | `reason` (`health`, `totem_pop`, `unknown_player`, `thunder`), `message`, `reconnect_s` (seconds until it rejoins, null if it stays offline); never has coordinates |
| `death` | `bot` |
| `totem_pop` | `left` (totems left); needs `totem.pop_alert` |
| `no_totems` | the last totem popped; needs `totem.no_totems_alert` |
| `no_food` | `food` (the food level); needs `supplies.eat_warning` |
| `stalk` | `player`, `uuid`, `action` (`joined` or `left` the server); needs `stalk` |
| `queue_warning` | `queue_position`, `threshold` (the `queue_warning` entry passed); needs `queue_warning` |
| `session_limit` | `minutes_left` (the warning reached); needs `session_limit.minutes` |
| `test` | `bot`; sent by `/pp webhook test <n>` to that webhook alone, whatever its `events` |

Every JSON message also has `event` (the name above) and `time` (Unix seconds), for example
`{"event":"pull_done","player":"Notch","uuid":"...","trapdoor":[8,-60,0],"time":1796615074}`.
A pulled chamber sends `pull_done` only, not `chamber_forgotten` as well.

Sending never holds up the bot. Each URL gets its own queue of 64 events (new events are
dropped when it's full), and its events go out in order. A 429 is retried after its
`Retry-After` (at most 30 s), a 5xx or network error after 2 s, three tries in all. Any other
answer is final.
