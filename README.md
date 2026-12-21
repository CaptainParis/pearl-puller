# pearl_puller

A bot that waits next to your stasis chambers and pulls your ender pearl when you ask, so
you teleport back to it from anywhere.

Built on [Dripleaf](https://github.com/CaptainParis/dripleaf).

```sh
cargo run --release -- config.json
```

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

| command | |
|---|---|
| `/pp status` | time online, queue position, pulls done and failed, how many are waiting, chambers, pearls, food, health |
| `/pp chambers` | every chamber: owner (the name saved with it), label, trapdoor, how old the pearl is |
| `/pp pulls` | who's waiting for a pull (pulls run when you leave) |
| `/pp esp [on\|off]` | the overlay (below) |
| `/pp name [name\|off]` | show or set the base name: `load <name>` pulls your nearest chamber (`/pp base` too) |
| `/pp home` | home is where the bot stands now |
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
| `/pp leave` | disconnect and give the bot back |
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
| `/pp webhook ...`, `/pp apiuser ...`, `/pp tasks ...`, `/pp say <text>`, `/pp kick [player]`, `/pp restart` | owners only (below) |
| `/pp help [command]` | this list, or a command's options (`/pp help killaura`) |

Settings apply at once, except `view_distance` (the next login). A pilot (anyone on
`attach.allow`) can't change `server`, `auth`, `auth_cache`, `api.*`, `attach.*` (but
`attach.commands` and `attach.chat_prefix`) and `chambers_file`: those are config.json's, and so
are `home` (use `/pp home`) and `attach.allow` (use `/pp whitelist`). Secrets (`account`,
`api.users`, `api.admin_password`, `api.peer_password`, `webhooks`) only show as set or unset
and a pilot can't set them.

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
  run as an owner, and can't be `restart`, `reset`, `setup`, `set`, `unset`, `tasks`, `owner`,
  `webhook`, `apiuser`, `whitelist`, `leave` or `kick`. A timed task is gone once it ran;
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
restarts. Delete the file to go back to the config; a broken one, or settings that no longer
make a valid config, stop the bot at startup rather than quietly undoing the changes.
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
