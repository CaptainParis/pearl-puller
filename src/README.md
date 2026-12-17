# pearl_puller

A bot that waits next to your stasis chambers and pulls your ender pearl when you ask, so
you teleport back to it from anywhere.

```sh
cargo run --example pearl_puller -- config.json
```

## Using it

Whisper the bot (`/msg`). Public chat commands are off by default, because nickname plugins
can make anyone look like anyone there. See [Chat](CONFIG.md#chat) to turn them on. In public
chat only `pull` works; `label` and `forget` are whisper-only.

Incoming whispers are read in these forms: `Bob whispers: x`, `Bob whispers to you: x`,
`[Bob -> me] x`, `From Bob: x`, `Bob -> me: x` and `Bob whispered to you: x`. Only a server
line that starts with the name counts, never a line inside public chat.

- `pull` pulls your nearest chamber (`load`, `pearl`, `tp`, `teleport`, `warp` and `home`
  work too). The bot answers `on my way, 2 pearls left` (or `on my way, last pearl`).
- `pull <label>` pulls your nearest chamber with that label. The bot only pulls chambers in
  the world it is in. If all yours are in another world it says so (`messages.other_world`). A word that names none of your
  chambers (`load pls`) pulls your nearest one. In public chat that works only if you have
  one chamber, so `pull up` said to a friend doesn't spend a pearl; otherwise it is ignored.
  The API does the same. With `chat.unknown_label: "refuse"` the bot instead says `messages.unknown_chamber` and pulls nothing.
- `label <name>` names your newest chamber in the bot's world (`name` and `set` work too).
  After `name base`, `load base` pulls that one. A name is 1 to 32 letters, digits, `-` or
  `_`.
- `forget [label]` drops your nearest chamber (with that label) in the bot's world.

If you have a standby or armed pull queued, `pull` fires it.

Pulls have no cooldown; a request is queued at once. The bot sends at most one answer of
each kind (queued, named, forgot, refused) per player per `cooldown_s`, so `name base` and
then `load base` both get an answer. A command inside that window still works but gets no
answer. An empty message text doesn't count. It never replies to players who aren't in the
tab list or on the whitelist. The place in line counts the running job, the same in
whispers, the API and webhooks.

The bot walks to the chamber, flips the trapdoor, waits for the pearl to go, whispers you
the result and walks home. It never breaks or places blocks on the way. It clicks from
within `reach`, even through another trapdoor or glass. It runs one pull at a time and
queues the rest.

## Setting up a chamber

1. Build a stasis chamber: a water (or bubble) column that holds a thrown pearl, with a
   wooden or copper trapdoor where the pearl floats or up to 2 blocks above it, with only
   water or air in between (the rule ZenithProxy's Pearl+ uses). Trapdoors below the pearl
   or behind a solid block belong to other chambers and are ignored, and so are iron
   trapdoors, which the bot can't open by hand. With two trapdoors in the column (an open
   one on top that pearls drop through, and a waterlogged one where the pearl floats), the
   bot flips the lower one.
2. Stand where the bot can see you and throw your pearl into it. The bot reads the thrower
   from the spawn packet and never guesses the owner. If it can't see the thrower within
   about 2 seconds, that pearl is never pullable.
3. After about 5 seconds the chamber is registered to you and the bot whispers
   `chat.messages.saved` (`pearl saved` by default). A trapdoor with pearls from more than
   one person (or an unknown thrower) is ignored.

Chambers are saved to `chambers.json`, readable by the bot's user only. The bot won't start
if that file is corrupt.

A chamber with the nil UUID (`00000000-0000-0000-0000-000000000000`) as `pearl_uuid` is an
imported one. The first pearl the bot sees settle at its trapdoor without a known thrower becomes its pearl.

A chamber is forgotten when:

- its trapdoor is no longer a wooden or copper trapdoor,
- it was pulled,
- the server removes its pearl while the bot is within 16 blocks and you stay online, or
- you whisper `forget [label]` (your own chambers only).

A pearl removed because you logged out doesn't count. Since 1.21.2 your pearl leaves the
world while you're offline and comes back when you log in.

If the pearl isn't there when the bot arrives, it waits up to 40 server ticks, then tells
you and keeps the chamber. Use `forget` to drop a chamber you know is empty.

A pull is done when the server removes the pearl entity and you are still online about 20
server ticks later. If you logged out instead, the pearl went with you; the bot reports that
and keeps the chamber. If the bot is kicked, respawns or changes dimension during a job
(also on the walk there), the job fails. A job (walk there, click, walk back) takes at most 90 seconds. The bot skips the
walk home when someone else is waiting.

## Config

The config is a JSON file and every field is optional. [CONFIG.md](CONFIG.md) lists every
key with its limits and defaults, and the chat settings (`chat.public_commands`, prefixes,
reply targets, message texts). Minimum:

```json
{ "server": "localhost", "account": "pearl_puller", "home": [100, 64, -20] }
```

`pearl_puller config.json --check` checks the config and the chambers file. Config errors
name the file. With no file the bot says it runs on the defaults, and it warns when the
server is `localhost` with an offline account.

If the connection drops, the bot rejoins after 5 s. Each quick disconnect in a row doubles
the wait, up to 10 minutes. A session of 5 minutes or more starts over at 5 s. Each attempt
is logged.

## HTTP API and webhooks

With `api.enabled` the bot has an HTTP API for pulling, arming, standby, cancel and status.
Players log in with HTTP Basic auth. [API.md](API.md) has the endpoints, errors, limits
and the webhook events. Browsers are refused, and `api.bind` must be
loopback or a Tailscale address.

## Attach

With an `attach` section the bot runs an [`azalea-attach`](../../../azalea-attach) listener.
A vanilla 1.21.4 client can connect to it, take the bot over without the server seeing a
reconnect, and hand it back by disconnecting.

```json
"attach": {
  "bind": "127.0.0.1:25570",
  "client_auth": "online",
  "allow": ["069a79f4-44e9-4726-a5be-fca90e38aaf5"],
  "refresh": "on"
}
```

- `allow` grants full control of the bot's account to everyone on it while they're attached.
  Empty (the default) lets nobody in.
- `bind` must be loopback or a private address unless `"allow_public_bind": true`.
- `client_auth` is `online` (checked with Mojang's session server, no offline fallback) or
  `offline` (loopback binds only). Bad settings refuse to start.
- `refresh`: `on` makes the bot lower and restore its view distance once per attach so the
  client gets complete chunks. The server sees those two settings changes. `off` sends
  nothing extra.
- `server_list`: what the listener shows in a client's multiplayer list, as ZenithProxy
  does. Every field is optional:

  ```json
  "server_list": {
    "motd_game": "§8[§b{name}§8] §aIn game §8| §7online §f{online}\n§7pilot: §f{pilot}",
    "motd_queue": "§8[§b{name}§8] §eIn queue §f{position} §8| §7ETA §f{eta}\n§7queued §f{queued} §8| §7online §f{online}",
    "motd_offline": "§8[§b{name}§8] §cOffline §8| §7reconnecting",
    "icon": "head"
  }
  ```

  `§` color codes work and `\n` starts the second line. `{name}` is the bot, `{online}` the
  time since it connected, `{pilot}` who is attached (`nobody`). The queue line is used while
  the server says `Position in queue: N` (2b2t, in chat, the action bar or the tab list
  header). It has `{position}`, `{queued}` (time in the queue) and `{eta}`, estimated from
  how fast the position went down over the last 20 minutes (`?` until it has moved). The
  queue ends at `Connected to the server` or after 90 s without a position. `icon`:
  `"head"` is the bot's face from its skin (fetched from Mojang's texture server only;
  Steve's face for accounts without one), `"none"`, or the path of a 64x64 PNG.

While someone is attached:

- The bot starts no pulls. Queued ones wait.
- A running pull (or the walk home after one) stops where it is and fails with `attached`.
- New requests (whispers and `POST /pull`) get `busy`.
- The bot's own chat doesn't reach the server, so whisper replies from that time (`busy`,
  `failed: bot is being controlled`) are held, at most 8, and sent after the detach, one a
  second.

`POST /detach` (any API user) disconnects the attached client and gives the bot back.

## Supplies

The bot carries pearls to drop after pulls and food to eat. With `supplies.barrel` set to a
barrel (or chest) it can reach, it restocks when idle:

- It walks to the barrel when it has fewer than `keep_pearls` pearls (only if `drop_pearls`
  is above 0) or fewer than `keep_food` food items, takes whole stacks until it has enough,
  and walks home. It makes at most one trip every `restock_every_s` seconds. A trip that
  fails or brings nothing doubles that wait, up to 1 hour; a good trip resets it.
- It eats when its food bar (0 to 20) is below `eat_below` (0 never eats). It eats anything
  with food value except chorus fruit (it teleports), rotten flesh, spider eyes, poisonous
  potatoes, pufferfish, suspicious stew and golden apples. If the food bar doesn't go up, it
  tries again after 10 s, doubling up to 5 minutes.

Restocking and eating happen only while no pull is queued or running and nobody is attached.
An attach or a new pull stops a trip or a meal where it is.

A barrel is optional; pulls never need one. Without it the bot drops and eats what it
carries, and with no pearls left it skips the drop (a pull then ends without the one-second
hand-over wait). On a Hard server give it some food so it can't starve over a long uptime:
walking and healing slowly drain its food bar.

## Speed

The bot clicks on the first client tick it can: an armed pull or a fired standby the moment
the owner's pearl is back in its world, a plain pull as soon as it's in reach. To shave the
rest:

- Park `home` within `reach` (4.5) of your chambers, so there is no walk at all.
- Use Smart Standby (addon) or `/standby`. The bot already holds at the chamber, so a pull
  is one click.
- A pull that comes in while the bot walks home after the last one starts from where it is.
- "Pulled" is confirmed half a second after the pearl is gone (if its owner is still
  online), which frees the bot for the next pull.

## Between pulls

While nothing is queued or running and nobody is attached, the bot does the following:

- `anti_afk`: swings its arm every `every_s` seconds so the server doesn't kick it for being
  AFK.
- `auto_look`: looks at the nearest player within `range` blocks.
- Once a minute, if it is more than `reach` from home (and within 100 blocks), it walks
  back.
- `auto_kill` (off by default): attacks the nearest mob within `range` blocks (at most 6;
  vanilla reach is 3) with its best sword or axe, moved to the first hotbar slot if it's in
  the main inventory. It lands one full-strength hit each time its attack cooldown runs
  out. `mobs` picks the targets: living entity ids such as `"zombified_piglin"` (items, XP
  orbs and other non-living entities are never hit), plus `"hostile"` for every hostile mob
  except endermen and zombified piglins. Empty (the default) means `["hostile"]`. An
  unknown id stops the bot at startup. Players are never attacked. With `skip_named` (on by
  default) mobs with a name tag are left alone.

  For a gold farm, park the bot at the kill spot (set `home` there) and give it a sword:

  ```json
  "home": [100, 128, -40],
  "auto_kill": { "enabled": true, "range": 3.0, "mobs": ["zombified_piglin"] }
  ```

  It fights only while idle, and stops during a pull or while someone is attached. Angry
  piglins hit back, so keep `auto_totem` on and give it food (`supplies`).

`auto_totem` (on by default) keeps a totem of undying in the offhand whenever nobody is
attached, also during pulls.

## Releases

Releases tagged `pearl-puller-v*` ship ready-made Linux binaries of this example
(`pearl_puller-ARCH-linux.tar.gz` with its `.sha256`) for x86_64 and aarch64.

## Combat hooks

`combat.rs` has a `Combat` trait the bot asks before walking, before each click, every tick
during a job, and when the server says the bot was hit. It answers `Go`, `Pause` or `Abort`.
The example ships `NoCombat`, which always says go. Put your own in `State::combat`. Paused
time still counts toward the 30 second click limit and the job deadline, and an abort fails
the pull.

The example uses an offline-mode account. See the other examples for Microsoft accounts.

## Credits

Design inspired by ShaysBot's auto pearl (MIT) and PearlPlus.
