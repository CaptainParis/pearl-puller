# pearl_puller config

Config file and chat settings for [pearl_puller](README.md).

## Config file

A JSON file, every field optional. Nothing in it has to be edited by hand: an owner changes
it all in game (see [README](README.md#owners)), and what they change is kept in `station.json`
and wins over this file. The bot reads it again within about 10 seconds after it changes,
no restart needed: `server`, `account`, `auth`, `auth_cache`, `api`, `chambers_file` and
`attach` (except `attach.commands`, `attach.chat_prefix`, `attach.allow` and
`attach.spectator_allow`) keep their running
values until a restart, and the log says so. A file that doesn't parse is ignored (the log
says why) and the old config stays. Settings changed in game (`/pp set`) still win over it.

```json
{
  "server": "localhost",
  "account": "pearl_puller",
  "auth": "offline",
  "auth_cache": "azalea-auth.json",
  "home": [100, 64, -20],
  "reach": 4.5,
  "whitelist": ["069a79f4-44e9-4726-a5be-fca90e38aaf5"],
  "verify_ticks": 40,
  "max_clicks": 4,
  "cooldown_s": 30,
  "queue_cap": 8,
  "view_distance": 4,
  "chambers_file": "chambers.json",
  "drop_pearls": 1,
  "pearl_limit": 10,
  "anti_afk": { "enabled": true, "swing": true, "every_s": 60, "rotate": false, "walk": false, "jump": false, "sneak": false },
  "auto_look": { "enabled": true, "range": 12.0 },
  "auto_totem": true,
  "totem": { "health": 0, "pop_alert": false, "no_totems_alert": false },
  "auto_armor": false,
  "auto_respawn": { "enabled": true, "delay_ms": 0 },
  "auto_reconnect": { "delay_s": 5, "max_attempts": 0 },
  "notify": { "events": [] },
  "friends": [],
  "ignore": [],
  "stalk": [],
  "queue_warning": [],
  "session_limit": { "minutes": 0, "warnings_min": [10, 5, 1] },
  "tasks": [],
  "spectators": { "enabled": true, "follow": false },
  "action_limiter": { "enabled": false, "movement": true, "distance": null, "home": null, "min_y": null, "inventory": true, "breaking": true, "interact": true, "ender_chest": true, "use_item": true, "book_signing": true, "chat": true, "server_commands": true, "respawn": true, "items": [] },
  "chat_history": { "enabled": false, "seconds": 300, "max": 100, "spectators": true },
  "coord_obf": { "mode": "off", "offset_x": 0, "offset_z": 0, "owners": false },
  "auto_disconnect": { "enabled": false, "health": true, "health_below": 6, "totem_pop": false, "min_totems": 1, "unknown_player": true, "thunder": true, "while_attached": false, "reconnect": 300 },
  "visual_range": { "enabled": false, "enter": true, "leave": true, "ignore": [], "ignore_chamber_owners": true, "cooldown_s": 60 },
  "auto_kill": { "enabled": false, "range": 3.5, "mobs": [], "skip_named": true, "tps_adapt": true, "target_players": false },
  "supplies": {
    "barrel": [104, 64, -20],
    "keep_pearls": 16,
    "keep_food": 16,
    "eat_below": 14,
    "eat_health": 0,
    "food_mode": "all",
    "restock_every_s": 60
  },
  "api": {
    "enabled": false,
    "bind": "127.0.0.1:8095",
    "users": { "069a79f4-44e9-4726-a5be-fca90e38aaf5": "a long random password" },
    "admin_password": ""
  },
  "chat": {
    "public_commands": false,
    "prefix": "",
    "reply_to": "whisper",
    "notify_to": "whisper",
    "whisper_format": "/msg {player} {message}",
    "public_format": "{player}, {message}",
    "anti_spam": {
      "enabled": true,
      "length": 8,
      "chars": "abcdefghijklmnopqrstuvwxyz0123456789",
      "format": " [{}]",
      "whispers": true
    },
    "commands": {
      "pull": ["pull", "load", "pearl", "tp", "teleport", "warp", "home"],
      "label": ["base", "label", "name", "set"],
      "forget": ["forget"]
    },
    "messages": {
      "saved": "pearl saved",
      "on_my_way": "on my way ({label}), {left}",
      "failed": "failed: {reason}",
      "reasons": { "stuck": "the server is lagging, try again" }
    }
  }
}
```

- `server`, `account`: the server address and the account's name (its email address with
  `"auth": "microsoft"`). Neither may be empty. If the connection drops, the bot rejoins after 5 s. Each
  quick disconnect in a row doubles the wait, up to 10 minutes. A session of 5 minutes or
  more starts over at 5 s.
- `auth_cache`, `chambers_file`: file names inside the bot's folder (no absolute paths, no
  `..`, not empty). A folder in the name (`data/chambers.json`) is made if it's missing.
- `chambers_file`: the saved chambers, readable by the bot's user only. The bot won't start
  if it is corrupt. A chamber is forgotten when it was pulled, when its trapdoor is no
  longer a wooden or copper trapdoor, when the server removes its pearl while the bot is
  within 16 blocks and you stay online, or when you whisper `forget`. A pearl removed
  because you logged out doesn't count: since 1.21.2 your pearl leaves the world while
  you're offline and comes back when you log in. An entry with the nil UUID
  (`00000000-0000-0000-0000-000000000000`) as `pearl_uuid` is an imported chamber: the first
  pearl without a known thrower that settles at its trapdoor becomes its pearl.
- `auth`: `offline` (default; `account` is the name) or `microsoft` (`account` is the
  account's email, used only to tell cached logins apart). A Microsoft login is cached in
  `auth_cache` and refreshed automatically. Run `pearl_puller config.json --login` once to
  log in: it prints a link and a code to enter at microsoft.com/link, then exits. If the
  cached login stops working, the bot prints the same link in its log and waits. If the
  host keeps getting "too many sign-ins from this address", run `--login` on another
  computer with the same `account` and copy its `auth_cache` file to the host: the bot uses
  the cached token without signing in for about a day.
- `log_coords` (off): print block coordinates in the log; off leaves them out.
- `home`: where the bot waits and walks back to after a pull. Without it, home is where the
  bot stands when it first goes out to pull, once it stands near one of its chambers. It is
  not the spawn point: on a server with a queue, like 2b2t, that is the queue. A `home`
  more than 100 blocks (in x or z) from that spot and from every chamber is replaced by that
  spot, with a log line, because the bot would walk off after each pull. The bot skips the
  walk home when another pull is waiting, and a pull that comes in during the walk starts
  from where the bot is. Home belongs to the dimension it was settled in: from another
  dimension the bot doesn't walk to the same coordinates.
- `whitelist`: player UUIDs. If not empty, only these players may use the bot. Everyone can
  only ever pull their own chambers. Someone not on it gets no answer at all, not even
  `pearl saved`. The log says so (`... but they aren't on the whitelist`, `ignored a
  command from ...`). The list controls only who may use the bot, not who joins anything.
  A player who isn't in the tab list never gets an answer either.
- `cooldown_s`: per-player time between answers of the same kind (queued, named, forgot,
  refused), in wall-clock time (it runs on while the bot is offline). A command inside that
  time still works but gets no answer. Pulls have no cooldown. Maximum 86400, as for
  `anti_afk.every_s` and `supplies.restock_every_s`.
- `queue_cap` (1 to 256, default 8): jobs waiting at once. The bot runs one job at a time.
  The place in line (`{place}`) counts the running job. If the bot loses the connection,
  the pulls still waiting fail with `disconnected` (ask again once it's back); armed pulls
  and standbys stay.
- `view_distance` (2 to 32 chunks, default 4): the render distance the bot asks the server
  for. It only needs its chambers around it, and fewer chunks cost less memory, CPU and
  traffic. A pearl is seen when it is thrown inside this distance.
- `reach` (over 0, at most 6, default 4.5, vanilla's block reach): how close the bot's eyes
  get to a trapdoor or barrel. A chamber already in reach is clicked without a step, also
  through another trapdoor or glass, so park `home` within 4.5 blocks of your chambers for
  the fastest pulls.
- `max_clicks` (1 to 4, default 4): clicks per pull. The bot clicks again only after the
  server has acked the last click and the trapdoor it reports still hasn't moved 10 server
  ticks later, so a lagging server never gets a second click that would shut the trapdoor
  again. Server time arrives only every 20 ticks and counting starts at the first update
  after the ack, so a retry comes 20 to 40 server ticks after the ack.
- `drop_pearls`: pearls the bot drops to you after a pull, so you can stash a new one right
  away. 0 drops none. Skipped when another pull is waiting, so that one starts at once.
- `supplies`: the bot's own pearls (to drop after pulls) and food. A barrel is optional;
  without one the bot uses what it carries, and with no pearls left it skips the drop.
  - `barrel`: a barrel or chest the bot can reach. When idle, the bot walks to it if it has
    fewer than `keep_pearls` pearls (only if `drop_pearls` is above 0) or fewer than
    `keep_food` food items (only if `eat_below` is above 0), takes whole stacks until it
    has enough, and walks home.
  - `restock_every_s`: at most one trip in this time. A trip that fails or brings nothing
    doubles the wait, up to 1 hour; a good trip resets it. A trip that an attach or a pull
    cut short isn't counted, and the bot goes again within 30 s.
  - `eat_below` (0 to 20): the bot eats when its food bar is below this. 0 never eats. It
    eats anything with food value except chorus fruit, golden apples and the unsafe foods
    (see `unsafe_food`). It never uses the food on the
    block it looks at (after a pull, that is your trapdoor). If the food bar doesn't go up
    within 8 s, it lets the food go and tries again after 10 s, doubling up to 5 minutes.
    Shortcut: `/pp autoeat` (`eat`); `/pp help autoeat` lists the options below.
  - `eat_health` (0 to 20 half hearts, default 0 = off): also eat when health is below this,
    if the food bar isn't full (a full bar can't eat).
  - `eat_warning` (off): when the bot should eat and has nothing it may eat, log it, tell
    the attached player and send the webhook event `no_food`, at most every 10 minutes.
  - `unsafe_food` (off): also eat rotten flesh, spider eyes, poisonous potatoes, pufferfish
    and suspicious stew. Chorus fruit and golden apples are never eaten, except
    a golden apple named in a whitelist.
  - `food_mode` (`all`) and `food_list` (item ids like `"cooked_beef"`, the `minecraft:`
    prefix optional): `whitelist` eats only the listed items (and those even if unsafe),
    `blacklist` everything but them. The same rule picks what is taken from the barrel. An
    unknown id stops the bot at startup (or refuses the setting).

  Restocking and eating happen only while no pull is queued or running and nobody is
  attached. An attach or a new pull stops a trip or a meal where it is. On a Hard server
  give the bot food, or it can starve over a long uptime.
- `pearl_limit`: chambers one player may have (0 is no limit). A pearl past the limit isn't
  saved and its owner is told.
- `base_name` (default none): `load <base_name>` pulls the sender's nearest chamber here, in
  public chat too, so no chamber needs a label. It covers chambers saved before it was set.
  The admin can change it while the bot runs with `/pp name <name>` (attached) or
  `POST /base_name`; that is kept in `station.json` next to the chambers file and wins over
  this setting. `/pp name off` turns it off. `home` and `attach.allow` can be changed the same
  way (`/pp home`, `/pp whitelist`), and every other key with `/pp set` (below).
- `anti_afk`, `auto_look`, `auto_kill`: what the bot does while nothing is queued or running
  and nobody is attached. Once a minute it also walks back home if it is more than `reach`
  (and at most 100 blocks) away.
  - `anti_afk`: `enabled` is the master switch. With `swing` (on) it swings its arm about
    every `every_s` seconds (at least 1; give or take a fifth, so the swings don't come on
    the dot) so the server doesn't kick it for being AFK. More actions, all off by default,
    each every so many ticks (10 to 1728000, give or take a fifth; the first one a delay after
    it is turned on) and only while idle: `rotate` (a random look, `rotate_ticks`), `walk`
    (a step of one or two blocks from home and back, `walk_ticks`), `jump` (`jump_ticks`;
    `only_in_liquid` jumps only in water or lava), `sneak` (half a second, `sneak_ticks`).
    `safe_walk` (on) is kept for compatibility (walks always stay on solid floor at home's
    level: every block between home and the spot is a full block with two blocks of air above it,
    never off an edge, onto a trapdoor, water or lava), and only if the bot stands within 2.5
    blocks of home. A walk never starts during a pull or an attach and stops if one comes in.
    Shortcut: `/pp afk` (`antiafk`).
  - `auto_look`: looks at the nearest player within `range` blocks (0 or more).
  - `auto_kill` (off by default): attacks the nearest mob within `range` blocks of its eyes,
    measured to the nearest point of the mob (at most 6; vanilla reach is 3, and more than
    3 counts as 3), with its best sword or axe, one full-strength hit each time its attack
    cooldown runs out. Like a player it looks at the mob first and hits a moment later,
    only with the mob under its crosshair and no block in between. A weapon in the hotbar
    is used on the move; one in the main inventory is only fetched while the bot stands
    still. `mobs` picks the targets: entity ids such as
    `"zombified_piglin"`, plus `"hostile"` for every hostile mob except endermen and
    zombified piglins. Empty means `["hostile"]`. An unknown id stops the bot at startup.
    Non-living entities are never attacked. With `skip_named` (on by default; ZenithProxy's
    ignoreNamedMobs) mobs with a name tag are left alone. With `tps_adapt` (on by default) the bot waits out
    the cooldown at the server's speed, measured from the server's clock: at 10 TPS a sword
    hit comes every 1.4 s instead of 0.6 s, so every hit is a full one on a lagging server.
    More options (shortcut `/pp killaura`, `/pp help killaura`):
    - `attack_delay_ticks` (0 to 200): ticks to wait after a hit on top of the cooldown.
    - `target_players` (off): also attack players, never a friend, a chamber owner, someone
      on `attach.allow`, `whitelist` or `visual_range.ignore`, nor a player the bot can't
      name from the tab list.
    - `target_hostile` (on): `"hostile"` in `mobs`; off leaves only the listed ids.
    - `target_neutral` (off): endermen, zombified piglins, wolves, bees, iron golems, polar
      bears, llamas, pandas, dolphins and goats. With `only_aggressive` (on) only those that
      show anger: an enderman that is staring, a wolf or a bee with anger time (the server
      doesn't say whom they are angry at). The others don't show it, so they are left alone
      unless `only_aggressive` is off or `mobs` names them.
    - `weapon_switch` (on) holds the best weapon first; `weapon_type` (`any`, `sword`,
      `axe`) and `weapon_material` (`any`, `diamond`, `netherite`) narrow the choice (none
      of that kind: the bot fights with what it holds).
    - `raycast` (on): check that nothing solid is between bot and mob. Off hits through
      blocks, which the server may refuse.
    - `priority`: `nearest` (default) or `none` (the first mob found, no search for the
      nearest).

    For a gold farm, set `home` to the kill spot, give
    the bot a sword and food, and keep `auto_totem` on:

    ```json
    "home": [100, 128, -40],
    "auto_kill": { "enabled": true, "range": 3.0, "mobs": ["zombified_piglin"] }
    ```
- `visual_range` (off by default): tells you when another player comes into or leaves the
  bot's view (a player entity appears or is removed; the bot itself and players not in the
  tab list are skipped for a moment, then dropped, and nothing is told while the bot is in
  the queue or offline; the queue texts are read for this). Alerts go to
  the webhooks as `player_entered` and `player_left`, and to the attached player's chat.
  `enter` and `leave` pick which are told. `ignore` lists player names or UUIDs never
  told about, and `ignore_chamber_owners` (on by default) also skips everyone who has a
  chamber or is being (or was just) pulled. `cooldown_s` (at most 86400) is how long
  before the same player is told about again: an enter inside it is silent, and so is its
  leave. A world change or a reconnect clears who is in range without telling anything,
  and counts the players told about as seen then, so those back inside `cooldown_s` are
  not told again; players already in range after a fresh process start are told once, as
  they come into view. Switching `visual_range` on while players are in view lists them
  without an enter (their leave is told). Coordinates go to a webhook only with `coords`.
  Shortcut: `/pp vr`; `/pp vr list` says when it is off.
- `friends`: player names or UUIDs. Never alerted about by `visual_range` and never a
  reason for `auto_disconnect`. Shortcut: `/pp friend`.
- `auto_disconnect` (off by default, after ZenithProxy's autoDisconnect): the bot leaves the
  server when one of these happens, and only while it is in the game (never in the queue):
  - `health` (on) with `health_below` (1 to 20, default 6): health drops to or below it.
  - `totem_pop` (off) with `min_totems` (0 to 40, default 1): a totem popped and the totems
    left (inventory and offhand) are `min_totems` or fewer.
  - `unknown_player` (on): a player comes into view who isn't in `visual_range.ignore`,
    `friends`, a chamber owner or on the attach allow list. Works with `visual_range` off.
  - `thunder` (on): it is thundering. The weather is always read (it changes rarely), so
    switching this on while it thunders leaves at the next tick.
  - `while_attached` (off): also leave while someone is attached. Off, nothing happens
    while a pilot is attached.

  Before leaving it saves the chambers, tells the attached player, logs a line and sends
  the webhook event `auto_disconnect` (reason and message, never coordinates). `reconnect`
  is `"never"` (stay offline until `POST /connect` or a restart) or the seconds to wait before
  rejoining (1 to 86400, default 300). An autolog that follows another within an hour
  of being back online doubles the wait each time (up to 6 hours, or the set wait if
  longer); an hour online without one starts it over. Shortcut: `/pp autolog` (`ad`).
- `auto_totem` (on by default): keeps a totem of undying in the offhand whenever nobody is
  attached, also during pulls. A totem in the hotbar gets there with the swap-hands key,
  also on the move. One in the main inventory needs a click in the inventory, which the bot
  only makes while it stands idle (clicks made while walking get a bot flagged), so keep a
  spare totem in the hotbar. Shortcut: `/pp autototem` (`totem`). Options under `totem`:
  - `health` (0 to 20 half hearts, default 0 = always): take a totem into the offhand only
    when health is below this (checked every tick). Until then the offhand is left alone,
    and the old offhand item is not put back afterwards.
  - `pop_alert` (off): log a pop, tell the attached player and send the webhook event
    `totem_pop` (with the totems left).
  - `no_totems_alert` (off): the same when the last totem popped (`no_totems`).
- `auto_armor` (off): puts on the best armour the bot carries (leather to netherite, by
  tier): into an empty slot by a shift-click, over a worse piece by swapping with a hotbar
  slot. Only while idle and standing still, and only with what is in the inventory (it never
  goes to the barrel). Elytra and other things in an armour slot are left alone. Shortcut:
  `/pp autoarmor`.
- `auto_respawn` (on, ZenithProxy's autoRespawn): respawns after dying, `delay_ms` (0 to
  60000) after the death. Off leaves the bot on the death screen. With someone attached the
  bot waits for them, and respawns when they leave if it is still dead. A death is logged,
  told to the attached player and sent as the webhook event `death`. Shortcut: `/pp
  autorespawn`.
- `auto_reconnect`: `delay_s` (1 to 3600, default 5) is the wait before the first rejoin
  after a disconnect or a failed connection; each quick one in a row (a session under
  5 minutes) doubles it, up to 10 minutes (or `delay_s` if longer). `max_attempts`
  (default 0 = no limit): after that many quick ones in a row the bot stays offline until
  `POST /connect` or a restart. `auto_disconnect.reconnect` sets its own wait. Shortcut:
  `/pp autoreconnect`.
- `ignore` (names or UUIDs): commands from these players get no answer, and they are never
  alerted about (`visual_range.ignore` is part of this list). `/pp ignore` (`vr ignore` too).
- `stalk` (names or UUIDs): when one of them joins or leaves the server (the tab list changes)
  the log, an attached pilot and the webhook event `stalk` say so. Players already online at
  the login are not "joined". Only while the bot is in the game, not in the queue.
  `/pp stalk`.
- `queue_warning` (positions, 1 to 100000, at most 16): when the queue position drops to or
  below one of them, the pilot and the webhook event `queue_warning` are told, once per
  position and queue. `/pp queuewarning`.
- `session_limit`: the bot can't know the server's session time limit, so tell it:
  `minutes` (0 is off, at most 10080) from the login, and `warnings_min` (default
  `[10, 5, 1]`, at most 16): the minutes before the end to warn at, each once per session
  (the pilot and the webhook event `session_limit`). A warning at or past the limit is
  skipped. `/pp sessionlimit`.
- `tasks` (at most 16): `{"when": {"kind": "interval", "every_s": 600}, "command": "afk on"}`.
  `when` is `{"kind": "timed", "at": <Unix seconds>}` (once, removed after it ran),
  `{"kind": "interval", "every_s": 10 to 604800}` (counted from the start) or
  `{"kind": "event", "event": "connect" | "disconnect" | "death"}`. `command` is a bot command as
  typed after `/pp`, up to 200 characters. In game only an owner adds one and it runs only while
  that owner is one; `restart`, `reset`, `setup`, `tasks`, `owner`, `webhook`, `apiuser`,
  `whitelist`, `leave`, `kick`, `help` and any `set`/`unset` of a locked or secret setting are
  refused, and an event task can't `reconnect`. `/pp tasks`.
- `notify`: `events` lists the webhook events that ping the `mention` of a `discord`
  webhook (see [API.md](API.md#webhooks)): `death`, `disconnected`, `auto_disconnect`,
  `totem_pop`, `no_totems`, `no_food`, `player_entered`, `connected` or any other event
  name. Empty (the default) pings nobody. Shortcut: `/pp notify`.
- `verify_ticks` (at least 1): server ticks to wait for the pearl once the trapdoor flipped, counted from
  the server's time updates, not the bot's clock. After 30 seconds the bot gives up and
  tells you it's stuck. A pull is done when the server removes the pearl and you are still
  online half a second later. If you logged out instead, the pearl went with you and the
  chamber is kept. If the pearl isn't there when the bot arrives, it waits up to 40 server
  ticks, then tells you and keeps the chamber (`forget` drops it). A whole job (walk there,
  click, walk back) takes at most 90 seconds, and fails if the bot is kicked, respawns or
  changes dimension.
- `api`, `webhooks`: see [API.md](API.md). Owners manage the webhooks in game (`/pp webhook`),
  which replaces this list. `api.bind` may be empty if `peer_bind` is set;
  both empty is an error. `peer_password` needs `peer_bind`.
- `attach`: see [Attach](README.md#attach). Whisper replies made while someone is attached
  are held, at most 8, and sent after the detach, one a second. `attach.server_list` sets
  what the listener shows in a client's multiplayer list. `attach.commands` (default
  `["status", "chambers", "pulls", "esp", "killaura", "autoeat", "autototem", "settings"]`)
  are the bot's command names the attached player may type as `/<name>`; each must be a
  command of `/pp help`, and none should be a command the server has (so `home`, `help`, `tp`
  and `msg` are not in the default). `attach.chat_prefix` (default `"!"`, up to 3 characters,
  `""` is off) makes a chat message that starts with it a bot command. Every field is
  optional:

  ```json
  "server_list": {
    "motd_game": "§8[§b{name}§8] §aIn game §8| §7online §f{online}\n§7pilot: §f{pilot}",
    "motd_queue": "§8[§b{name}§8] §eIn queue §f{position} §8| §7ETA §f{eta}\n§7queued §f{queued} §8| §7online §f{online}",
    "motd_offline": "§8[§b{name}§8] §cOffline §8| §7reconnecting",
    "icon": "head"
  }
  ```

  `§` color codes work and `\n` starts the second line. `{name}` is the bot, `{online}` the
  time since it connected, `{pilot}` who is attached (`nobody` if no one). `motd_queue` is
  used while the server says `Position in queue: N` (2b2t; in chat, the action bar or the
  tab list header), until `Connected to the server` or 90 s without a position. It also has
  `{position}`, `{queued}` (time in the queue) and `{eta}`, estimated from how fast the
  position went down over the last 20 minutes (`?` until it has moved). `icon`: `"head"` is
  the bot's face from its skin (Steve's face without one), `"none"`, or the path of a 64x64
  PNG.
  `attach.spectator_allow` (UUIDs, empty by default) are the players who may only watch; the
  ones on `allow` may watch too. `/pp spectator whitelist` changes it while the bot runs. It
  applies at once, also when this file changes. `attach.max_spectators` (default 4, 1 to 16)
  applies after a restart.
- `spectators`: `enabled` (on) lets clients watch the bot and a pilot `/pp swap`; off, nobody
  can and those watching are disconnected. `follow` (off) locks a spectator's camera to the
  bot, off lets them fly (`/pp playercam`). Only an owner changes `enabled`.
- `action_limiter`: what a pilot who isn't an owner may do while `enabled` (off). Owners are
  never limited. `movement` off stops all movement; `distance` is the most blocks from `home`
  (x and z; `null` is no limit) and `home` is `[x, z]` (`null`: the bot's home, else where the
  bot stood when the pilot got control); `min_y` is the lowest y (`null`: no limit, between
  -2048 and 2048). `inventory` (container clicks, dropping), `breaking`, `interact` (blocks
  and entities), `ender_chest`, `use_item`, `book_signing`, `chat`, `server_commands` and
  `respawn` can each be turned off. `items` are item ids (`"tnt"`, `"minecraft:ender_pearl"`,
  at most 256) that can't be used, placed or dropped. `distance` must be over 0. Only an
  owner changes it (`/pp actionlimiter`).
- `chat_history`: with `enabled` the bot keeps the last `seconds` (1 to 3600, default 300) of
  chat, at most `max` lines (1 to 1000, default 100), and sends it to a client when it attaches,
  and to spectators too with `spectators` (on). Only an owner changes it.
- `coord_obf` (EXPERIMENTAL): `mode` `off` or `constant`; `constant` shifts x and z by
  `offset_x` and `offset_z`, multiples of 16 within 3,554,416 blocks, for pilots and spectators
  who aren't owners, and for owners with `owners`. It reaches clients that connect after a
  change. The offsets are never shown in chat or in `/pp settings`. See the README for what
  it doesn't cover. Only an owner changes it (`/pp coordobf`).
- `chat`: see [Chat](#chat).

### Changing settings while the bot runs

Every key above can be changed from an attached client with `/pp set <path> <value>` (see
[While you're attached](README.md#while-youre-attached)). The changes are `settings` in
`station.json`, an object shaped like this file and merged over it; `/pp unset <path>` drops
one. A change is accepted only if the merged config passes the checks of this file.

- Applied at once: everything except the next two lists.
- Next login: `view_distance`.
- Only in this file: `server`, `auth`, `auth_cache`, `api.*`, `attach.*` (except
  `commands`, `chat_prefix`, `allow`, `spectator_allow`) and `chambers_file`; `home`,
  `attach.allow` and `attach.spectator_allow` are set with `/pp home`, `/pp whitelist` and
  `/pp spectator whitelist`.
- Only an owner: `action_limiter.*`, `chat_history.*`, `coord_obf.*`, `spectators.enabled`,
  `attach.commands` and `attach.chat_prefix`.
- Never shown or set: `account`, `api.users`, `api.admin_password`, `api.peer_password`,
  `webhooks` and `tasks` (shown as set or unset).

Errors name the config file. `pearl_puller config.json --check` checks the config and the
chambers file and exits. Old keys `public_chat`, `saved_message` and `chat.reply_public`
still load, mapped to `chat.public_commands`, `chat.messages.saved` and `chat.reply_to`,
with a warning at startup.

## Chat

- `public_commands`: also take commands from public chat, like `load base`. Only signed-in
  player chat counts (a chat packet that carries the sender's UUID, checked against the
  name). `/say`, server broadcasts and plugin-formatted chat that arrives as a system
  message are ignored, so nobody can pass as you. Use it only on servers where display
  names can't be faked. Only `pull` commands work in public chat, only for players
  with a chamber in the bot's world, and only with the name of one of their chambers
  (`load base`): a bare `load`, or a word that names none of them, is ignored, because
  every bot on the server reads the same line. Without a `prefix`, any line that starts with a pull
  word (`home`, `tp`) is a command, and the bot warns at startup.
- `public_system_chat`: on servers that send public chat as plain `<Name> text` lines
  instead of signed player chat (2b2t does), also take those (`<Name> text` or
  `<[Rank] Name> text`), with the name looked up in the tab list. ZenithProxy's Pearl+
  plugin does the same. Off by default, because a server or plugin message, a nickname or a
  chat bridge showing `<Name>` passes as that player (who can still only load their own
  pearls). Use it only where public chat isn't signed and names can't be changed.
- `strict` (default `false`): words after `word [label]` are ignored, by whisper and in
  public, so players can add random text to get past a repeated-message filter:
  `load crew xk3j9` pulls with the label `crew`, as Pearl+ does. `true` takes only commands
  that are exactly `word [label]`.
- `unknown_label`: what `load <word>` does when the word names none of your chambers.
  `"nearest"` (default) pulls your nearest. `"refuse"` answers with `messages.unknown_chamber`
  and pulls nothing, like Pearl+ with an unassigned keyword; then a pull needs a label you
  have (a bare `load` still pulls the nearest). In public chat such a word never pulls.
- `prefix`: a public command must start with this, for example `"!"` for `!load base`.
  Whispers never need it. No spaces.
- `reply_to`: accepted for compatibility; command replies, refusals, and failures always go by `/msg`.
- `notify_to`: accepted for compatibility; all notifications go by `/msg`, except a successful pull asked for in public chat which replies `{player}, pulled` in global chat (using `public_format` and `messages.pulled`).
- `whisper_format`: how the bot whispers. A command with `{player}` and `{message}`, for
  example `"/w {player} {message}"` or `"/tell {player} {message}"` for servers where `/msg`
  is taken. Incoming whispers are read in these forms: `Bob whispers: x`,
  `Bob whispers to you: x`, `[Bob -> me] x`, `From Bob: x`, `Bob -> me: x` and
  `Bob whispered to you: x`. A whisper in another form is ignored, with a log line.
- `public_format`: how a public answer looks. It must contain `{message}` and may contain
  `{player}`. It can't start with `/`: a public answer is never a command.
- Every line the bot says is one chat line: `whisper_format`, `public_format`, the
  `anti_spam` settings and all `messages` can't contain a line break or `§` (servers kick
  for both). The bot sends at most one line a second, whoever it is for; lines that come
  faster wait their turn (up to 8 for at most 2 minutes). Past 8, the oldest of the least
  important lines is dropped: how a pull ended beats other lines, which beat acks like
  `on my way` or `pearl saved`.
- A pull by chat within 10 seconds after your last one ended is ignored, so a line sent
  twice doesn't pull a second chamber.
- `anti_spam` (on by default): appends a random tag to every line the bot sends, so a server's
  repeated-message filter doesn't block it. `length` (1 to 64) characters are picked from
  `chars` and put where `{}` is in `format` (exactly one `{}`). For example `" [{}]"` gives
  `on my way [mrqtl7b7]` with `length` 8. `whispers`: tag whispers too. Lines are cut to 256
  characters, keeping the tag and the whisper command with the player's name: the message
  is what gets shorter.
- `commands`: the words for each command. Single words without spaces; no word in two
  lists. Matching ignores case.
- `messages`: every line the bot says. Set only the ones you want to change; `""` turns that
  message off. Placeholders in braces are filled in:

  | key | default | placeholders |
  |---|---|---|
  | `saved` | pearl saved | |
  | `limit_reached` | you already have {limit} pearls saved, not this one | `{limit}` |
  | `on_my_way` | on my way ({label}), {left} | `{label}`, `{left}` |
  | `queued` | queued #{place} ({label}), {left} | `{place}`, `{label}`, `{left}` |
  | `pearls_none_left` | last pearl | |
  | `pearls_one_left` | 1 pearl left | |
  | `pearls_left` | {count} pearls left | `{count}` |
  | `labelled` | newest chamber named {label} | `{label}` |
  | `no_chamber` | you own no pearl here | |
  | `other_world` | your pearls are in another world | |
  | `away` | I'm away from the chambers, try again soon (the bot is over 300 blocks from the chamber) | |
  | `bad_label` | a name is 1 to 32 letters, digits, - or _ | |
  | `forgot` | forgot chamber {label} | `{label}` |
  | `pearl_gone` | your pearl ({label}) is gone, throw a new one (whispered when a chamber's pearl goes without a pull, and again 5 min later if no new pearl is saved there; `""` turns it off) | `{label}` |
  | `unknown_chamber` | you have no pearl by that name (`forget`, and `load` with `unknown_label: "refuse"`) | |
  | `not_online` | you must be online | |
  | `busy` | busy | |
  | `pull_cooldown` | (unused: pulls have no cooldown) | |
  | `already_queued` | already queued | |
  | `queue_full` | queue full, try later | |
  | `reply_cooldown` | (unused: no answer inside `cooldown_s`) | |
  | `pulled` | pulled | |
  | `pulled_unseen` | your pearl went, but I didn't see you arrive (the owner wasn't seen within 3 blocks of the chamber 12 s after; no public line or pearl drop then) | |
  | `pulled_public` | (empty: off) said in public chat after a pull worked, e.g. `Member of divinity has been pulled!` | `{player}` |
  | `public_after_pull_delay_s` | 0 (seconds, 0 to 3600) wait before saying `pulled_public`; dropped if the bot disconnects meanwhile | |
  | `failed` | failed: {reason} | `{reason}` |
  | `restarting` | pull cancelled: the bot is restarting, ask again (whispered to the owners of a pull running or queued when the bot gets SIGTERM or ctrl-c, if they are online; `""` turns it off) | |

  `{left}` is one of the three `pearls_*` lines. `{reason}` comes from `messages.reasons`:
  `owner_offline`, `unreachable`, `pearl_missing`, `disconnected`, `flipped`, `no_change`,
  `stuck`, `owner_left`, `attached`, `expired`, `standby_expired` (a standby nobody fired),
  `cancelled` (a cancel isn't whispered, since you asked for it). The HTTP API and webhooks
  ignore `messages` and use the default English text in `message`. Scripts should go by the
  `reason` keys, not this text.

## Signing in through your own computer

If the host keeps getting "too many sign-ins", send just the sign-in through your
computer's connection. Connect with a SOCKS tunnel back to your computer:

```sh
ssh -R 1080 user@host
```

Then, in that session:

```sh
sudo -u <bot user> env HTTPS_PROXY=socks5h://127.0.0.1:1080 sh -c 'cd <bot folder> && <path to pearl_puller> config.json --login'
```

Restart the bot once afterwards; it uses the cached sign-in.
