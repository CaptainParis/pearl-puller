# pearl_puller

A bot that waits next to your stasis chambers and pulls your ender pearl when you ask, so
you teleport back to it from anywhere.

Built on [Dripleaf](https://github.com/CaptainParis/dripleaf).

```sh
cargo run --profile dist -- config.json
```

Build the bot you deploy with `cargo build --profile dist --locked` (what the release
workflow builds: fat LTO, stripped). `--release` is for development and tests.

## Using it

Whisper the bot (`/msg`):

- `pull` pulls your nearest chamber (`load`, `pearl`, `tp`, `teleport`, `warp` and `home`
  work too). The bot whispers `on my way, 2 pearls left` (or `on my way (base), 2 pearls left`).
- `pull <base>` pulls your nearest chamber with that base name. A word that names none of
  your chambers pulls the nearest one (see `chat.unknown_label`).
- `base <name>` names your newest chamber (`label`, `name` and `set` work too). A name is 1 to 32
  letters, digits, `-` or `_`.
- `forget [base]` drops your nearest chamber (with that base name).

Commands work only on your own chambers in the world the bot is in. Public chat commands
are off by default, because nickname plugins can make anyone look like anyone there; see
[Chat](CONFIG.md#chat) to turn them on. In public chat only `pull <base>` and the bot's base name
work; a bare `pull` there is ignored. With a base name set (say `hogwarts`),
`load hogwarts` pulls your nearest chamber at that bot, no label needed.

The bot walks to the chamber, flips the trapdoor, waits for the pearl to go, and walks home.
All acknowledgements, notifications, and failures go via `/msg`; when a pull requested in
global chat succeeds, the bot replies `{player}, pulled` in global chat (and whispers for
whisper/API pulls). It never breaks or places blocks. It runs one pull at a time and queues
the rest.

## Setting up a chamber

1. Build a stasis chamber: a water (or bubble) column that holds a thrown pearl, with a
   wooden or copper trapdoor where the pearl floats or up to 2 blocks above it, with only
   water or air in between. Iron trapdoors are ignored, because the bot can't open them by
   hand. With two trapdoors in the column, the bot flips the lower one.
2. Stand where the bot can see you and throw your pearl into it. The bot reads the thrower
   from the spawn packet and never guesses the owner. A pearl whose thrower it can't see
   within about 2 seconds is never pullable.
3. After about 5 seconds the chamber is registered to you and the bot whispers
   `pearl saved`. A trapdoor with pearls from more than one person is ignored, and a pearl
   thrown into someone else's chamber while they're offline isn't saved.

Chambers are saved to `chambers.json`. A chamber is forgotten once it is pulled, or when
its trapdoor or pearl is gone; [CONFIG.md](CONFIG.md) has the exact rules under
`chambers_file`.

## Config

The config is a JSON file and every field is optional. Minimum:

```json
{ "server": "localhost", "account": "pearl_puller", "home": [100, 64, -20] }
```

[CONFIG.md](CONFIG.md) lists every key with its limits and defaults: Microsoft accounts
(the default is an offline account), the whitelist, supplies, what the bot does between
pulls, and the chat settings. `pearl_puller config.json --check` checks the config and the
chambers file. The command line takes one config file and one flag (`--check` or `--login`);
anything more is an error.

For the fastest pulls, set `home` within `reach` (4.5 blocks) of your chambers, so the bot
doesn't have to walk.

## HTTP API and webhooks

With `api.enabled` the bot has an HTTP API for pulling, arming, standby, cancel and status.
[API.md](API.md) has the endpoints, errors, limits and the webhook events.

## Attach

With an `attach` section the bot runs an
[`azalea-attach`](https://github.com/CaptainParis/dripleaf/tree/main/azalea-attach)
listener. A vanilla 1.21.4 client can connect to it, take the bot over without the server
seeing a reconnect, and hand it back by disconnecting.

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
- `spectator_allow`, `max_spectators`: see [Spectators](#spectators).
- `refresh`: `on` makes the bot lower and restore its view distance once per attach so the
  client gets complete chunks. The server sees those two settings changes. `off` sends
  nothing extra.
- `server_list`: what the listener shows in a client's multiplayer list; see
  [CONFIG.md](CONFIG.md).
- `commands`: names the attached player can type as `/<name>` without `/pp`. Default:
  `status`, `chambers`, `pulls`, `esp`, `killaura`, `autoeat`, `autototem`, `settings`.
- `chat_prefix` (default `!`): a chat message that starts with it is a bot command, never
  sent to the server. `""` turns it off.

While someone is attached the bot starts no pulls: queued ones wait, a running one fails
with `attached`, and new requests get `busy`. Whisper replies from that time are sent after
the detach. `POST /detach` (any API user) disconnects the attached client.

### While you're attached

Commands are answered by the bot in your chat and never reach the server: `/pp <command>`,
`!<command>` typed in chat, and `/<command>` for the names in `attach.commands` (a short
default list; names a server has, like `/home` or `/tp`, are left out so they still reach it).
A typo like `/ppp` does go to the server. An unknown command names the closest one.
See [CHEATSHEET.md](CHEATSHEET.md) for a full reference of every command, alias, subcommand, and setting.

| command | |
|---|---|
| `/pp status` | time online, queue position, pulls done and failed, how many are waiting, chambers, pearls, food, health |
| `/pp chambers` | every chamber: owner (the name saved with it), label, trapdoor, how old the pearl is |
| `/pp pulls` | who's waiting for a pull (pulls run when you leave) |
| `/pp esp [on\|off]` | the overlay (below) |
| `/pp name [name\|off]` | show or set the base name: `load <name>` pulls your nearest chamber (`/pp base` too) |
| `/pp home [<x> <y> <z>]` | home is where the bot stands now (exact sub-block position) or the given coordinates |
| `/pp whitelist [add <name>\|rm <name>]` | who may join (attach to) the bot; no argument lists them. A name must be online, or give a UUID. Pulling isn't affected |
| `/pp killaura [on\|off\|range <n>\|mobs <ids>\|tps on\|off\|...]` | the kill aura (`auto_kill`); no argument shows it. `ka`; also `delay <ticks>`, `players\|hostile\|neutral\|aggressive\|named\|raycast on\|off`, `custom add\|del\|clear <id>`, `weaponswitch on\|off`, `weapontype any\|sword\|axe`, `weaponmaterial any\|diamond\|netherite`, `priority none\|nearest` |
| `/pp vr [on\|off\|enter on\|off\|leave on\|off\|ignore add\|rm <name>\|list]` | `visual_range`: alerts when a player enters or leaves the bot's view; `list` shows who is in range. `vr ignore` is `/pp ignore` |
| `/pp autolog [on\|off\|health on\|off\|<hp>\|totem on\|off\|<n>\|unknown on\|off\|thunder on\|off\|attached on\|off\|reconnect <s>\|never]` | `auto_disconnect` (`ad` works too): leave the server on low health, a totem pop, a stranger in view or thunder; no argument shows it |
| `/pp friend [list\|add <name>\|rm <name>]` | `friends`: never alerted about and never a reason to autolog. A name must be online, or give a UUID (`f` works too) |
| `/pp autoeat [on\|off\|<food>\|keep <n>\|...]` | eat below this food level (`supplies.eat_below`), 0 never; `keep` is `supplies.keep_food`. `eat`; also `health <n>`, `hunger <n>`, `warning\|unsafe on\|off`, `mode all\|whitelist\|blacklist`, `list [add\|del <item>\|clear]` |
| `/pp autototem [on\|off\|health <n>\|popalert on\|off\|nototems on\|off]` | `auto_totem` and `totem` (`totem` is a name for the command too) |
| `/pp autoarmor [on\|off]` | `auto_armor`: put on the best armour carried |
| `/pp autorespawn [on\|off\|delay <ms>]` | `auto_respawn` |
| `/pp autoreconnect [delay <s>\|attempts <n>\|attempts off]` | `auto_reconnect`: the first rejoin wait and how many tries (off: no limit) |
| `/pp notify [<event> on\|off\|clear]` | `notify.events`: which webhook events ping the webhook's `mention` (`death`, `disconnect`, `autolog`, `pop`, `nototems`, `nofood`, `enter`, `online`) |
| `/pp afk [on\|off\|<seconds>]`, `/pp look [on\|off\|<blocks>]` | `anti_afk`, `auto_look`. `afk` also takes `swing\|rotate\|walk\|jump\|sneak on\|off`, `rotate\|walk\|jump\|sneak delay <ticks>`, `walk safe on\|off`, `jump liquid on\|off` (`antiafk`) |
| `/pp drop <n>`, `/pp limit <n>` | `drop_pearls`, `pearl_limit` (`off` is 0) |
| `/pp settings [group]` | the groups, or a group's settings and values (`*` marks one changed from config.json) |
| `/pp get <path>` | one setting, by JSON path (`auto_kill.range`; an unambiguous end like `eat_below` works) |
| `/pp set <path> <value>` | change any setting. The value is JSON, or `on`/`off`, or plain text, or a list (`zombie,husk`). It is checked like the config at startup: a bad value is refused and nothing changes |
| `/pp unset <path>` | back to config.json's value |
| `/pp setup <name>` | a new station: base name, home where the bot stands, every chamber forgotten (say it twice) |
| `/pp reset` | forget every chamber (say it twice); they are kept in `chambers.json.bak-<time>` first, and pearls must be thrown again |
| `/pp leave` | disconnect and give the bot back (a spectator: stop watching) |
| `/pp swap [force]` | a pilot becomes a spectator and the bot resumes; a spectator who may drive takes control when nobody has it. `force` (owners) drops the pilot first. `spectate` and `detach` are the pilot's half |
| `/pp playercam [on\|off]` | spectators' camera follows the bot's view (`spectators.follow`), or flies free; no argument toggles |
| `/pp spectator [list]` | who is watching, and whether spectating is on |
| `/pp spectator on\|off`, `whitelist [add\|rm <name>]`, `kick <name>` | owners: allow spectating at all; the list of players who may only watch (pilots may too); disconnect a spectator. `spec` works too |
| `/pp actionlimiter [on\|off\|movement\|inventory\|breaking\|interact\|enderchest\|useitem\|booksigning\|chat\|servercommands\|respawn on\|off\|distance <n>\|off\|home here\|bot\|<x> <z>\|miny <y>\|off\|items list\|add\|rm <item>\|clear]` | owners: what a pilot who isn't an owner may do (`al` works too). Owners are never limited |
| `/pp chathistory [on\|off\|seconds <n>\|max <n>\|spectators on\|off]` | owners: the bot keeps the chat it sees and sends it to a client that joins |
| `/pp coordobf [off\|constant <x> <z>\|random\|owners on\|off]` | owners, experimental: shift the x and z a client sees (below) |
| `/pp reconnect` | disconnect and rejoin in a moment; chambers are kept. `requeue` is the same (there is no queue skip: the bot goes to the back of the line) |
| `/pp respawn` | respawn now if the bot is dead (`respawn on\|off\|delay <ms>` is still `autorespawn`) |
| `/pp rotate <yaw> <pitch>`, `rotate yaw <y>`, `rotate pitch <p>` | look in a direction |
| `/pp tablist [page]` | the players online, 36 to a page |
| `/pp inv [hold <slot>\|drop <slot>\|swap <a> <b>]` | the items by slot (1-9 hotbar, 10-36 inventory, 37-40 armour, 41 offhand); `hold` takes 1-9, `swap` needs a hotbar slot or 41, `drop` is for owners. Not while a container is open |
| `/pp ignore [list\|add <name>\|rm <name>]` | `ignore`: commands from these players are ignored and they're never alerted about. A name or a UUID, stored as typed (no need to be online) |
| `/pp stalk [list\|add <name>\|rm <name>]` | `stalk`: you and the webhook event `stalk` are told when one of them joins or leaves the server (from the tab list) |
| `/pp queuewarning [list\|add <n>\|rm <n>]` | `queue_warning`: you and the webhook event `queue_warning` are told when the queue position drops to or below one of these |
| `/pp sessionlimit [<minutes>\|off\|warn add\|rm <minutes>]` | `session_limit`: the server's session time limit, as you tell it, and the minutes before its end to warn at (webhook event `session_limit`). `sessiontimelimit` works too |
| `/pp owner [list\|add <name>\|rm <name>]` | who the owners are; owners change them |
| `/pp webhook ...`, `/pp apiuser ...`, `/pp tasks ...`, `/pp say <text>`, `/pp kick [player]`, `/pp restart` | owners only (below); `kick` also drops a spectator |
| `/pp help [command]` | this list, or a command's options (`/pp help killaura`) |

Settings apply at once, except `view_distance` (the next login). A pilot (anyone on
`attach.allow`) can't change `server`, `auth`, `auth_cache`, `api.*`, `attach.*` and
`chambers_file`: those are config.json's, and so
are `home` (use `/pp home`) and `attach.allow` (use `/pp whitelist`). Secrets (`account`,
`api.users`, `api.admin_password`, `api.peer_password`, `webhooks`) only show as set or unset
and a pilot can't set them.

### Spectators

A client on `attach.allow` (or `attach.spectator_allow`, players who may only watch) can watch
the bot instead of driving it. A spectator has a view of its own in spectator mode, follows
the bot's camera (`/pp playercam`), and nothing it sends reaches the server. Spectators
join while someone has control, or with nobody in control (the bot goes on with its work),
and a pilot gives up control with `/pp swap` and keeps watching. At most
`attach.max_spectators` (4, 1 to 16; applies after a restart) watch at once.
`attach.spectator_allow` is the first list; `/pp spectator whitelist` changes it while the
bot runs and it is then kept in `station.json` (`spectator_allow`). `spectators.enabled`
(`/pp spectator on|off`) switches spectating for everyone; off, a pilot can't `swap` and the
spectators are disconnected.

A spectator who isn't an owner may only look: `status`, `chambers`, `pulls`, `vr list`,
`tablist`, `inv`, `help`, `settings`, `get`, `spectator list`, and `swap` and `leave` for
themselves. Everything else is refused. An owner has every command wherever they are. Commands
are checked against who sent them, not who is in control. Replies go to everyone attached.
The webhook event `spectator` says when one joined or left.

### Action limiter, chat history and coordinate offsets

All three are owner-only settings (`/pp set` too) and apply to the running attach at once.

- Action limiter (`action_limiter`, off by default): while on, every pilot who isn't an owner is
  held to it: no moving, or not farther than `distance` blocks from `home` (the bot's home, or
  `home here`/`<x> <z>`) or below `min_y`; no inventory clicks or dropping, block breaking,
  use of blocks and entities, ender chests, using the held item, signing books, chat, server
  commands, respawning; and the items in `items` can't be used, placed or dropped. A refused
  action is not sent to the server and the pilot is told. The bot's own commands always work.
  Owners are never limited, and it is checked again whenever the owners change.
- Chat history (`chat_history`, off by default): the bot keeps the last `seconds` (up to 3600)
  of chat, at most `max` (up to 1000) lines, and sends it to a client that attaches and, with
  `spectators`, to those who start watching.
- Coordinate offsets (`coord_obf`, EXPERIMENTAL, off): `mode` `constant` shifts x and z by
  `offset_x`/`offset_z` (multiples of 16) in what a client is sent, and shifts what it sends
  back. `/pp coordobf random` picks an offset a few million blocks out and keeps it. It
  applies to pilots and spectators who aren't owners (`owners` on includes owners) and only to
  clients that connect after the change. Offsets are never said in chat or shown in settings.
  Not covered: item components with coordinates (lodestone compasses), text with coordinates
  (chat, titles, death messages), what the client types (`/tp 100 64 100`), the nether's
  scaling, and biomes; see the
  [azalea-attach README](https://github.com/CaptainParis/dripleaf/tree/main/azalea-attach#coordinate-obfuscation-experimental)
  for the packet list. Don't rely on it to hide a base.

### Owners

Owners are pilots who can also do what only config.json could, so the file never needs
editing. They are kept in `station.json` (`owners`). While none are stored, the owner is the
first `attach.allow` entry of config.json, if that player may still attach; with none, the
first player allowed to attach who attaches. The owner is written to `station.json` the first
time that player attaches, so changing config.json's list later doesn't hand the bot to
someone else. `/pp owner add|rm <name>` (owners only) changes them; the last owner can't be
removed, not even by themselves.

- The locked settings: an owner can `/pp set` `server`, `auth`, `auth_cache`, `api.*` and
  `attach.*` (except `attach.allow`, `home` and `chambers_file`, which stay as above), and
  `account`, `api.admin_password` and `api.peer_password`. They apply after a restart: the
  value is saved in `station.json`, the reply says so and the running value stays until then.
  `/pp unset` takes one back to config.json's.
- A secret is never said back to anyone, owners included: replies say `set` or `unset`, and
  an error that would hold the value doesn't. The chat line with it never reaches the server
  when it is typed as `/pp ...` or `!...`. `/webhook` and `/apiuser` are always the bot's;
  for the rest type the `/pp` or `!` form, since a bare `/set` goes to the server unless
  `attach.commands` lists it. The bot never logs a command's text.
- `/pp webhook`: `list` (number, format, events, coords, mention; the URL is only "url set"),
  `add <url> [format discord|json] [events a,b|all] [coords on|off]`, `rm <n>`,
  `<n> events|coords|mention|format <value>`, `test <n>` (sends a `test` event to that one
  webhook) and `reset` (config.json's again). A URL is https, or http to localhost. They are
  saved in `station.json` and replace config.json's `webhooks`; they apply at once.
- `/pp apiuser add <name|uuid> <password>` (12 to 128 characters) and `rm <name|uuid>`:
  `api.users` for the next start.
- `/pp tasks`: `add timed <delay> <command>` (once), `add interval <every> <command>` (10 s to
  7 d) or `add event connect|disconnect|death <command>`, `rm <n>`, `list`. Times are `90`,
  `90s`, `10m`, `2h`, `1d`. At most 16 tasks, kept in `station.json`; a task is a bot command
  run as the owner who added it (only owners add them), for as long as they are one, and can't be
  `restart`, `reset`, `setup`, `tasks`, `owner`, `webhook`, `apiuser`, `whitelist`, `leave`, `kick`,
  `swap`, `spectate`, `spectator`, `actionlimiter`, `chathistory`, `coordobf` or a `set`/`unset` of
  a locked or secret setting. A timed task is gone once it ran;
  intervals count from the start. An event task can't `reconnect`. `connect` runs when the
  bot is in the game (not in the queue).
- `/pp say <text>`: a chat line from the bot (up to 256 characters, commands too), through the
  chat queue, so it goes out after you detach. `/pp kick [player]` drops the pilot.
- `/pp restart` (said twice within 20 seconds) tells the owners of the pulls waiting, as a
  stop does, and exits with code 75. The Dripleaf unit has `Restart=always`, which restarts
  on any exit, after its `RestartSec`; a unit with `Restart=on-failure` restarts on 75 too.
  Without a service manager the bot just stops.

The HTTP API has no settings route, so an admin login has nothing to change there.

What these commands change is kept in `station.json` next to `chambers.json` (`settings`
holds the changed settings, shaped like config.json) and wins over the config, across
restarts. Delete the file to go back to the config; a broken one, or a setting that doesn't
exist, stops the bot at startup rather than quietly undoing the changes. A value that no
longer makes a valid config is dropped (the file is kept as `station.json.bad-<time>`).
Older station.json files with `base_name` and `killaura*` fields still load.

The overlay is on when you attach and only your client sees it. Every chamber of the
bot's world glows in its owner's colour with a label above it (owner, chamber label); a
chamber whose pearl is gone shows grey "empty". The spot the bot stands on glows green and the
supply barrel yellow, outlines only. Outlines and labels show through walls. At most 256
chambers are drawn (the nearest). They are client-side display entities the server never
hears of, gone when you detach, and drawn again after a respawn or a dimension change.
Chambers remember their owner's name, so labels still show it when the owner is offline.

## Releases

Releases tagged `pearl-puller-v*` ship Linux binaries (`pearl_puller-ARCH-linux.tar.gz`
with its `.sha256`) for x86_64 and aarch64.

## Credits

Design inspired by ShaysBot's auto pearl (MIT) and PearlPlus.
