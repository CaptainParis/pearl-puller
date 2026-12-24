# pearl_puller cheatsheet

Quick reference for every bot command, alias, subcommand, player chat command, JSON setting path, CLI flag, HTTP route, and webhook event.

See [README.md](README.md), [CONFIG.md](CONFIG.md), and [API.md](API.md) for full details.

---

## Common recipes

### Switch between driving and spectating (`/swap`)

```text
/pp swap                # pilot -> spectator (bot resumes); allowed spectator -> pilot
!swap                   # same using attach.chat_prefix
/pp swap force          # owner: drop current pilot and take control
```

- `swap` is **not** in default `attach.commands` (`status`, `chambers`, `pulls`, `esp`, `killaura`, `autoeat`, `autototem`, `settings`), so bare `/swap` will go to the server unless added to `attach.commands`. Always use `/pp swap` or `!swap`.
- While spectating, non-owner accounts (even pilots on `attach.allow`) are read-only; only **owners** can run mutating commands like `/pp ka on` while spectating.

### Move vs clear the stand block (`home`)

- **Move it**: take control, walk the bot to the exact spot (even a block edge or slab), and run `/pp home` — or run `/pp home <x> <y> <z>` (updates `station.json` immediately).
- **Clear / reset it**: there is no `/pp home off` or `/pp unset home` command. Remove `"home"` from `station.json` (and `config.json` if set) and restart.

### Check status & online players

```text
/pp status              # panel console or in-game
/pp tablist             # players seen in the bot's tab list
```

```sh
curl -u admin:<password> http://<api.bind>/status
```

---

## How commands work & permissions

### Where commands are accepted

- **Attached pilot / spectator**: `/pp <cmd>`, `!<cmd>` (`attach.chat_prefix`, default `"!"`, `""` disables), or bare `/<cmd>` for names listed in `attach.commands`.
  - Default `attach.commands`: `status`, `chambers`, `pulls`, `esp`, `killaura`, `autoeat`, `autototem`, `settings`.
  - Always routed to the bot (never sent to the server): `webhook`, `webhooks`, `hook`, `apiuser`, `owner`, `owners`.
- **Panel / HTTP console**: `POST /chat` with `/pp <cmd>` or `!<cmd>` runs as an **owner** and appends output to `GET /chat`.
- **Tasks**: run commands stored in `station.json` as the owner who added them.

### Value conventions

- **Switches**: `on`, `true`, `yes`, `enable` = `true`; `off`, `false`, `no`, `disable` = `false`.
- **List verbs**: `add`, `rm` / `remove` / `del`, `clear`.
- **Paths in `get`/`set`/`unset`**: case-insensitive, `-` normalized to `_`, empty segments stripped; unambiguous suffixes work (e.g. `eat_below` -> `supplies.eat_below`).

### Roles

| Role | Source | What they can run |
|---|---|---|
| **Spectator-only** | `attach.spectator_allow` (or `station.json` `spectator_allow`) | Read-only: `help`, `status`, `chambers`, `pulls`, `vr list`, `tablist`, `inv`, `settings`, `get`, `spectator [list]`, `swap`, `leave` |
| **Pilot** | `attach.allow` (or `station.json` `attach_allow`) | All live non-owner commands when driving (subject to `action_limiter`). **Read-only while spectating** unless also an owner. |
| **Owner** | `station.json` `owners` (defaults to first `attach.allow` entry, else first pilot to attach) | Every command (driving, spectating, or console); never action-limited; can set locked/secret settings for next restart; last owner cannot be removed. |

---

## All bot commands & subcommands

Prefix each with `/pp ` (or `!`). Bracketed aliases work identically.

### Status & info

| Command | Aliases | Subcommands / args | Role | Notes |
|---|---|---|---|---|
| `help` | `?` | `[<command>]` | any | List commands, or options for one command |
| `status` | `s` | — | any | Online time, queue, pulls, chambers, pearls, food, health, TPS |
| `chambers` | `c`, `list` | — | any | Every chamber (owner, label, trapdoor, dimension, age) |
| `pulls` | `queue`, `q` | — | any | Pull queue waiting to run |
| `esp` | `overlay` | `[on\|off]` | pilot | Toggle client-side chamber/home/barrel outlines (no arg toggles) |
| `tablist` | `tab`, `players` | `[<page>]` | any | Players online, 36 per page |

### Station & pearls

| Command | Aliases | Subcommands / args | Role | Notes |
|---|---|---|---|---|
| `name` | `base` | `[<name>\|off]` | pilot | Show/set/clear base name for `load <name>` (1–32 `[a-zA-Z0-9_-]`) |
| `home` | — | `[<x> <y> <z>]` | pilot | Set stand spot (`home`) to the bot's exact sub-block position or given coordinates |
| `drop` | — | `[<n>\|off]` | pilot | `drop_pearls` (`off`/`none` = 0) |
| `limit` | — | `[<n>\|off]` | pilot | `pearl_limit` per player (`off`/`none` = 0) |
| `setup` | — | `<name>` | pilot | New station: base name, home here, forget all chambers (say twice within 20 s) |
| `reset` | — | — | pilot | Back up & forget all chambers (say twice within 20 s) |

### Combat & survival

| Command | Aliases | Subcommands / args | Role | Notes |
|---|---|---|---|---|
| `killaura` | `ka` | *(none)* | pilot | Show killaura config and measured server TPS |
| | | `on\|off` | pilot | `auto_kill.enabled` |
| | | `<n>` \| `range <n>` | pilot | `auto_kill.range` (0 < n <= 6; vanilla reach caps at 3.0) |
| | | `mobs\|mob <id1> [id2 ...]` | pilot | Replace `auto_kill.mobs` (joined with `,`) |
| | | `custom\|targetcustom` `[add\|del\|rm\|remove <id>\|clear]` | pilot | Edit/view `auto_kill.mobs` |
| | | `tps on\|off` | pilot | `auto_kill.tps_adapt` (scale cooldown to server TPS) |
| | | `delay\|attackdelay <ticks>` | pilot | `auto_kill.attack_delay_ticks` (0–200 extra ticks) |
| | | `players\|player on\|off` | pilot | `auto_kill.target_players` |
| | | `hostile on\|off` | pilot | `auto_kill.target_hostile` |
| | | `neutral on\|off` | pilot | `auto_kill.target_neutral` |
| | | `aggressive\|onlyaggressive on\|off` | pilot | `auto_kill.only_aggressive` |
| | | `named\|ignorenamed on\|off` | pilot | `auto_kill.skip_named` |
| | | `weaponswitch\|switch on\|off` | pilot | `auto_kill.weapon_switch` |
| | | `weapontype\|type any\|sword\|axe` | pilot | `auto_kill.weapon_type` |
| | | `weaponmaterial\|material any\|diamond\|netherite` | pilot | `auto_kill.weapon_material` |
| | | `raycast on\|off` | pilot | `auto_kill.raycast` |
| | | `priority none\|nearest` | pilot | `auto_kill.priority` |
| `autoeat` | `eat` | *(none)* | pilot | Show `supplies` |
| | | `on` \| `off` | pilot | Sets `supplies.eat_below` to `14` or `0` |
| | | `<n>` \| `below\|hunger <n>` | pilot | `supplies.eat_below` (0–20) |
| | | `keep <n>` | pilot | `supplies.keep_food` |
| | | `health <n>\|off\|none` | pilot | `supplies.eat_health` (0–20 half hearts) |
| | | `warning\|warn on\|off` | pilot | `supplies.eat_warning` |
| | | `unsafe\|allowunsafefood on\|off` | pilot | `supplies.unsafe_food` |
| | | `mode all\|whitelist\|blacklist` | pilot | `supplies.food_mode` |
| | | `list [add\|del\|rm\|remove <item>\|clear]` | pilot | `supplies.food_list` |
| `autototem` | `totem` | *(none)* \| `on\|off` | pilot | Show or toggle `auto_totem` |
| | | `health <n>\|off\|none\|always` | pilot | `totem.health` (0–20; 0/`off`/`none`/`always` = always hold) |
| | | `popalert\|pop on\|off` | pilot | `totem.pop_alert` |
| | | `nototemsalert\|nototems\|none on\|off` | pilot | `totem.no_totems_alert` |
| `autoarmor` | `armor` | `[on\|off]` | pilot | Show or toggle `auto_armor` |
| `respawn` | — | *(none)* | pilot* | Respawn immediately if dead (`action_limiter.respawn` applies to non-owners) |
| `autorespawn` | `respawn` | `[on\|off]` \| `delay <ms>` | pilot | `auto_respawn.enabled`, `auto_respawn.delay_ms` (0–60000) |
| `autolog` | `autodisconnect`, `ad` | *(none)* \| `on\|off` | pilot | Show or toggle `auto_disconnect.enabled` |
| | | `health on\|off\|<hp>` | pilot | `auto_disconnect.health` or `auto_disconnect.health_below` (1–20) |
| | | `totem\|totems\|totempop on\|off\|<n>` | pilot | `auto_disconnect.totem_pop` or `auto_disconnect.min_totems` (0–40) |
| | | `unknown\|unknownplayer\|player on\|off` | pilot | `auto_disconnect.unknown_player` |
| | | `thunder on\|off` | pilot | `auto_disconnect.thunder` |
| | | `attached\|whileattached\|while on\|off` | pilot | `auto_disconnect.while_attached` |
| | | `reconnect <s>\|never\|off\|no` | pilot | `auto_disconnect.reconnect` (1–86400 or `"never"`) |
| `autoreconnect` | — | *(none)* \| `delay <s>` \| `attempts\|maxattempts <n>\|off\|none\|unlimited` | pilot | `auto_reconnect.delay_s` (1–3600), `max_attempts` (0–10000; 0 = unlimited) |

### Idle & movement

| Command | Aliases | Subcommands / args | Role | Notes |
|---|---|---|---|---|
| `afk` | `antiafk` | *(none)* \| `on\|off` \| `<seconds>` \| `every <seconds>` | pilot | `anti_afk.enabled`, `anti_afk.every_s` (1–86400) |
| | | `swing\|rotate\|walk\|jump\|sneak on\|off` | pilot | Toggle individual anti-AFK action |
| | | `rotate\|walk\|jump\|sneak delay <ticks>` | pilot | Action interval in ticks (10–1728000; `swing delay` sets `every_s`) |
| | | `walk safe on\|off` \| `safewalk on\|off` | pilot | Deprecated compat no-op (walks always check safe floor) |
| | | `jump liquid\|onlyinliquid on\|off` \| `onlyinliquid on\|off` | pilot | `anti_afk.only_in_liquid` |
| `look` | — | *(none)* \| `on\|off` \| `<blocks>` \| `range <blocks>` | pilot | `auto_look.enabled`, `auto_look.range` (>= 0) |
| `rotate` | — | `<yaw> <pitch>` \| `yaw <y>` \| `pitch <p>` | pilot | Set look direction (pitch -90 to 90; yaw wraps to [-180, 180)) |

### Inventory

Slots: `1–9` hotbar, `10–36` main inventory, `37–40` armor (head to feet), `41` offhand. Requires bot idle, stationary, hands free, and no container open.

| Command | Aliases | Subcommands / args | Role | Notes |
|---|---|---|---|---|
| `inventory` | `inv` | *(none)* \| `show\|list` | any | List items by slot and held hotbar slot |
| | | `hold\|select <1-9>` | pilot* | Select hotbar slot (`action_limiter.inventory` applies) |
| | | `swap <a> <b>` | pilot* | Swap two different slots; one must be `1–9` or `41` (`action_limiter.inventory` applies) |
| | | `drop <1-41>` | **owner** | Drop entire stack from slot |

### Players, alerts & queue

| Command | Aliases | Subcommands / args | Role | Notes |
|---|---|---|---|---|
| `whitelist` | `wl` | *(none)* | pilot | List who may attach (not the pull whitelist) |
| | | `add\|rm\|remove\|del <name\|uuid>` | **owner** | Edit `station.json` `attach_allow`; cannot remove self while attached or an owner |
| `friend` | `friends`, `f` | `[list]` \| `add\|rm\|remove\|del <name\|uuid>` | pilot | Edit `friends` (skip VR alerts & autolog; names must be online) |
| `ignore` | — | `[list]` \| `add\|rm\|remove\|del <name\|uuid>` | pilot | Edit `ignore` (stored as typed; removes from `visual_range.ignore` too) |
| `visualrange` | `vr` | *(none)* \| `on\|off` | pilot | Show or toggle `visual_range.enabled` |
| | | `list\|who` | any | Players currently in visual range |
| | | `enter on\|off` \| `leave on\|off` | pilot | `visual_range.enter` / `leave` |
| | | `cooldown <s>` | pilot | `visual_range.cooldown_s` (0–86400) |
| | | `ignore [add\|rm\|remove\|del <name\|uuid>]` | pilot | Same as `/pp ignore` |
| `stalk` | — | `[list]` \| `add\|rm\|remove\|del <name\|uuid>` | pilot | Join/leave tab-list alerts (`stalk` webhook) |
| `queuewarning` | `qw` | `[list]` \| `add\|rm\|remove\|del <pos>` | pilot | Warn when queue position <= `<pos>` (1–100000, max 16) |
| `sessionlimit` | `sessiontimelimit`, `stl` | *(none)* \| `<minutes>\|off\|none` | pilot | `session_limit.minutes` (0–10080) |
| | | `warn\|warnings add\|rm\|remove\|del <min>` | pilot | Edit `session_limit.warnings_min` (max 16) |
| `notify` | — | `[list]` \| `clear\|none` \| `<event> on\|off` | pilot | Webhook ping events: `death`/`died`, `disconnect`/`disconnected`, `autodisconnect`/`autolog`/`auto_disconnect`, `totempop`/`pop`/`totem_pop`, `nototems`/`no_totems`, `nofood`/`no_food`/`food`, `enter`/`entered`/`player_entered`/`playerentered`, `online`/`connected`/`join` |

### Spectators & attach control

| Command | Aliases | Subcommands / args | Role | Notes |
|---|---|---|---|---|
| `swap` | — | *(none)* \| `force` | any (`force`: **owner**) | Pilot -> spectator (bot resumes); allowed spectator -> pilot; `force` drops current pilot |
| `spectate` | `detach` | — | any | Pilot -> spectator |
| `playercam` | — | `[on\|off]` | pilot | Toggle or set `spectators.follow` |
| `spectator` | `spec` | `[list]` | any | Show spectating status or current spectators |
| | | `on\|off` | **owner** | `spectators.enabled` (off disconnects spectators and blocks `swap`) |
| | | `kick <name\|uuid>` | **owner** | Disconnect a spectator |
| | | `whitelist\|wl [list\|add\|rm\|remove\|del <name\|uuid>]` | **owner** | Edit `station.json` `spectator_allow` |
| `leave` | `disconnect` | — | any | Disconnect self (pilot or spectator) |

### Owner-only ops & security

| Command | Aliases | Subcommands / args | Role | Notes |
|---|---|---|---|---|
| `owner` | `owners` | `[list]` \| `add\|rm\|remove\|del <name\|uuid>` | list: pilot, edit: **owner** | Edit `station.json` `owners`; last owner cannot be removed |
| `actionlimiter` | `al` | *(none)* \| `on\|off` | **owner** | Toggle/show `action_limiter` (owners never limited) |
| | | `movement\|inventory\|breaking\|interact\|enderchest\|useitem\|booksigning\|chat\|servercommands\|respawn on\|off` | **owner** | Toggle individual pilot restriction |
| | | `distance <blocks>\|off\|none` | **owner** | Max X/Z distance from limiter home |
| | | `miny <y>\|off\|none` | **owner** | Lowest allowed Y (-2048 to 2048) |
| | | `home here\|bot\|off\|none\|<x> <z>` | **owner** | Centre for `distance` |
| | | `items [list\|clear\|add\|rm\|remove\|del <item>]` | **owner** | Item blacklist (max 256, `minecraft:` prefix stripped) |
| `chathistory` | — | `[on\|off]` \| `seconds <n>` \| `max <n>` \| `spectators on\|off` | **owner** | `seconds` 1–3600, `max` 1–1000 |
| `coordobf` | — | *(none)* \| `off` \| `constant <x> <z>` \| `random` \| `owners on\|off` | **owner** | EXPERIMENTAL; offsets are multiples of 16, never printed in chat; applies to newly connecting clients only |
| `webhook` | `webhooks`, `hook` | `[list]` \| `rm\|remove\|del <n>` \| `test <n>` \| `reset` | **owner** | 1-based `<n>`, max 8; URLs never echoed |
| | | `add <url> [format discord\|json] [events <a,b>\|all] [coords on\|off]` | **owner** | `https://` or loopback `http://` only |
| | | `<n> events\|event <a,b\|all>` \| `<n> coords\|coordinates on\|off` \| `<n> mention <ids\|off\|none>` \| `<n> format discord\|json` | **owner** | Update existing webhook |
| `apiuser` | — | *(none)* \| `add\|set <name\|uuid> <password>` \| `rm\|remove\|del <name\|uuid>` | **owner** | Password 12–128 chars; applies after restart |
| `tasks` | `task` | `[list]` \| `rm\|remove\|del <n>` | **owner** | Max 16 tasks stored in `station.json` |
| | | `add timed\|after\|in <delay> <cmd>` | **owner** | One-shot (1s–7d); durations: `90`, `90s`, `10m`, `2h`, `1d` |
| | | `add interval\|every <every> <cmd>` | **owner** | Repeating (10s–7d) |
| | | `add event\|on connect\|disconnect\|death <cmd>` | **owner** | Trigger on event (`reconnect` refused on event tasks) |
| `say` | — | `<text>` | **owner** | Queue chat line/command (max 256 UTF-16 units, no control/`§`) |
| `kick` | — | `[<player\|uuid>]` | **owner** | Disconnect current pilot, or named spectator |
| `reconnect` | `requeue` | — | pilot (offline: **owner**) | Leave and rejoin in 3 s (or start rejoin if offline/parked) |
| `restart` | — | — | **owner** | Save, notify waiting pullers, exit code `75` (say twice within 20 s) |

*Note on `tasks`*: tasks cannot run `restart`, `reset`, `setup`, `tasks`, `owner`, `webhook`, `apiuser`, `whitelist`, `leave`, `kick`, `swap`, `spectate`, `spectator`, `actionlimiter`, `chathistory`, `coordobf`, `help`, or `set`/`unset` on locked or secret settings.

### Settings meta-commands

| Command | Aliases | Subcommands / args | Role | Notes |
|---|---|---|---|---|
| `settings` | `setting`, `config` | `[<group>]` | any | List groups or keys/values (`*` = overridden in `station.json`) |
| `get` | — | `<path>` | any | Show one setting (secrets show `set`/`unset`; offsets hidden) |
| `set` | — | `<path> <value>` | pilot (locked/secret/owner-only: **owner**) | Value accepts JSON, `on`/`off`, plain text, or comma-separated list |
| `unset` | — | `<path>` | pilot (locked/secret/owner-only: **owner**) | Remove override from `station.json` (revert to `config.json`) |

---

## Player chat commands

Whispered via `/msg` (accepted incoming formats: `Bob whispers: x`, `Bob whispers to you: x`, `[Bob -> me] x`, `From Bob: x`, `Bob -> me: x`, `Bob whispered to you: x`).

| Intent | Default command words | Syntax | Public chat? | Notes |
|---|---|---|---|---|
| Pull | `pull`, `load`, `pearl`, `tp`, `teleport`, `warp`, `home` | `<word> [label]` | Only with `chat.public_commands: true` + `chat.prefix` + valid label or `base_name` | 10 s post-pull lockout; all replies/failures go by `/msg` (except successful public pull replies `{player}, pulled` globally) |
| Label | `base`, `label`, `name`, `set` | `<word> <name>` | Whisper only | Names newest chamber (1–32 `[a-zA-Z0-9_-]`) |
| Forget | `forget` | `<word> [label]` | Whisper only | Drops nearest chamber (or matching label) |

---

## Complete settings reference (all JSON paths)

Apply timing: **live** = immediate, **login** = next login, **restart** = saved to `station.json`, active next start.
Editability: **pilot**, **owner**, **cmd** (dedicated command only), **secret** (never echoed).

### Top-level / general

| Path | Default | Range / values | Apply | Edit |
|---|---|---|---|---|
| `server` | `"localhost"` | non-empty host[:port] | restart | owner |
| `account` | `"pearl_puller"` | non-empty name or MS email | restart | owner (secret) |
| `auth` | `"offline"` | `"offline"` \| `"microsoft"` | restart | owner |
| `auth_cache` | `"azalea-auth.json"` | relative path, no `..` | restart | owner |
| `chambers_file` | `"chambers.json"` | relative path, not `config.json`/`station.json`/`station` | restart | file only |
| `home` | `null` | `[x, y, z]` (floats for exact sub-block; integer triplet centers on block) or `null` | live | cmd (`/pp home`) |
| `base_name` | `""` | `""` or 1–32 `[a-zA-Z0-9_-]` | live | pilot |
| `log_coords` | `false` | bool | live | pilot |
| `whitelist` | `[]` | player UUIDs (empty = everyone may pull own) | live | pilot |
| `reach` | `4.5` | `(0, 6.0]` blocks | live | pilot |
| `verify_ticks` | `40` | `>= 1` server ticks | live | pilot |
| `max_clicks` | `4` | `1..=4` | live | pilot |
| `cooldown_s` | `30` | `0..=86400` s (reply cooldown, not pull) | live | pilot |
| `queue_cap` | `8` | `1..=256` | live | pilot |
| `view_distance` | `4` | `2..=32` chunks | login | pilot |
| `drop_pearls` | `1` | `u32` (0 = none) | live | pilot |
| `pearl_limit` | `10` | `usize` (0 = unlimited) | live | pilot |
| `auto_totem` | `true` | bool | live | pilot |
| `auto_armor` | `false` | bool | live | pilot |
| `friends` | `[]` | names or UUIDs | live | pilot |
| `ignore` | `[]` | names or UUIDs | live | pilot |
| `stalk` | `[]` | names or UUIDs | live | pilot |
| `queue_warning` | `[]` | `1..=100000`, max 16 | live | pilot |
| `tasks` | `[]` | max 16 `{when, command}` | live | cmd (`/pp tasks`, secret) |

### `auto_kill.*`

| Path | Default | Range / values | Apply | Edit |
|---|---|---|---|---|
| `auto_kill.enabled` | `false` | bool | live | pilot |
| `auto_kill.range` | `3.5` | `(0, 6.0]` (capped to 3.0 reach) | live | pilot |
| `auto_kill.mobs` | `[]` | entity IDs / `"hostile"` (empty = `["hostile"]`) | live | pilot |
| `auto_kill.skip_named` | `true` | bool | live | pilot |
| `auto_kill.tps_adapt` | `true` | bool | live | pilot |
| `auto_kill.attack_delay_ticks` | `0` | `0..=200` ticks | live | pilot |
| `auto_kill.target_players` | `false` | bool | live | pilot |
| `auto_kill.target_hostile` | `true` | bool | live | pilot |
| `auto_kill.target_neutral` | `false` | bool | live | pilot |
| `auto_kill.only_aggressive` | `true` | bool | live | pilot |
| `auto_kill.weapon_switch` | `true` | bool | live | pilot |
| `auto_kill.weapon_type` | `"any"` | `"any"` \| `"sword"` \| `"axe"` | live | pilot |
| `auto_kill.weapon_material` | `"any"` | `"any"` \| `"diamond"` \| `"netherite"` | live | pilot |
| `auto_kill.raycast` | `true` | bool | live | pilot |
| `auto_kill.priority` | `"nearest"` | `"nearest"` \| `"none"` | live | pilot |

### `supplies.*` & `totem.*`

| Path | Default | Range / values | Apply | Edit |
|---|---|---|---|---|
| `supplies.barrel` | `null` | `[x, y, z]` or `null` | live | pilot |
| `supplies.keep_pearls` | `16` | `u32` | live | pilot |
| `supplies.keep_food` | `16` | `u32` | live | pilot |
| `supplies.eat_below` | `14` | `0..=20` (0 = off) | live | pilot |
| `supplies.eat_health` | `0` | `0..=20` half hearts (0 = off) | live | pilot |
| `supplies.eat_warning` | `false` | bool | live | pilot |
| `supplies.unsafe_food` | `false` | bool | live | pilot |
| `supplies.food_mode` | `"all"` | `"all"` \| `"whitelist"` \| `"blacklist"` | live | pilot |
| `supplies.food_list` | `[]` | item IDs (`minecraft:` optional) | live | pilot |
| `supplies.restock_every_s` | `60` | `0..=86400` s | live | pilot |
| `totem.health` | `0` | `0..=20` half hearts (0 = always) | live | pilot |
| `totem.pop_alert` | `false` | bool | live | pilot |
| `totem.no_totems_alert` | `false` | bool | live | pilot |

### `anti_afk.*`, `auto_look.*`, `auto_respawn.*`, `auto_reconnect.*`

| Path | Default | Range / values | Apply | Edit |
|---|---|---|---|---|
| `anti_afk.enabled` | `true` | bool | live | pilot |
| `anti_afk.swing` | `true` | bool | live | pilot |
| `anti_afk.every_s` | `60` | `1..=86400` s | live | pilot |
| `anti_afk.rotate` | `false` | bool | live | pilot |
| `anti_afk.rotate_ticks` | `600` | `10..=1728000` ticks | live | pilot |
| `anti_afk.walk` | `false` | bool | live | pilot |
| `anti_afk.walk_ticks` | `1200` | `10..=1728000` ticks | live | pilot |
| `anti_afk.safe_walk` | `true` | bool (deprecated compat no-op) | live | pilot |
| `anti_afk.jump` | `false` | bool | live | pilot |
| `anti_afk.jump_ticks` | `1200` | `10..=1728000` ticks | live | pilot |
| `anti_afk.only_in_liquid` | `false` | bool | live | pilot |
| `anti_afk.sneak` | `false` | bool | live | pilot |
| `anti_afk.sneak_ticks` | `600` | `10..=1728000` ticks | live | pilot |
| `auto_look.enabled` | `true` | bool | live | pilot |
| `auto_look.range` | `12.0` | `>= 0` blocks (finite) | live | pilot |
| `auto_respawn.enabled` | `true` | bool | live | pilot |
| `auto_respawn.delay_ms` | `0` | `0..=60000` ms | live | pilot |
| `auto_reconnect.delay_s` | `5` | `1..=3600` s | live | pilot |
| `auto_reconnect.max_attempts` | `0` | `0..=10000` (0 = unlimited) | live | pilot |

### `auto_disconnect.*`, `visual_range.*`, `session_limit.*`, `notify.*`

| Path | Default | Range / values | Apply | Edit |
|---|---|---|---|---|
| `auto_disconnect.enabled` | `false` | bool | live | pilot |
| `auto_disconnect.health` | `true` | bool | live | pilot |
| `auto_disconnect.health_below` | `6` | `1..=20` half hearts | live | pilot |
| `auto_disconnect.totem_pop` | `false` | bool | live | pilot |
| `auto_disconnect.min_totems` | `1` | `0..=40` | live | pilot |
| `auto_disconnect.unknown_player` | `true` | bool | live | pilot |
| `auto_disconnect.thunder` | `true` | bool | live | pilot |
| `auto_disconnect.while_attached` | `false` | bool | live | pilot |
| `auto_disconnect.reconnect` | `300` | `1..=86400` s or `"never"` | live | pilot |
| `visual_range.enabled` | `false` | bool | live | pilot |
| `visual_range.enter` | `true` | bool | live | pilot |
| `visual_range.leave` | `true` | bool | live | pilot |
| `visual_range.ignore` | `[]` | names or UUIDs (merged with `ignore`) | live | pilot |
| `visual_range.ignore_chamber_owners` | `true` | bool | live | pilot |
| `visual_range.cooldown_s` | `60` | `0..=86400` s | live | pilot |
| `session_limit.minutes` | `0` | `0..=10080` (0 = off) | live | pilot |
| `session_limit.warnings_min` | `[10, 5, 1]` | max 16 `u32` | live | pilot |
| `notify.events` | `[]` | webhook event names that ping `mention` | live | pilot |

### `spectators.*`, `action_limiter.*`, `chat_history.*`, `coord_obf.*`

| Path | Default | Range / values | Apply | Edit |
|---|---|---|---|---|
| `spectators.enabled` | `true` | bool | live | **owner** |
| `spectators.follow` | `false` | bool | live | pilot |
| `action_limiter.enabled` | `false` | bool | live | **owner** |
| `action_limiter.movement` | `true` | bool | live | **owner** |
| `action_limiter.distance` | `null` | `(0, 30000000]` or `null` | live | **owner** |
| `action_limiter.home` | `null` | `[x, z]` or `null` | live | **owner** |
| `action_limiter.min_y` | `null` | `[-2048, 2048]` or `null` | live | **owner** |
| `action_limiter.inventory` | `true` | bool | live | **owner** |
| `action_limiter.breaking` | `true` | bool | live | **owner** |
| `action_limiter.interact` | `true` | bool | live | **owner** |
| `action_limiter.ender_chest` | `true` | bool | live | **owner** |
| `action_limiter.use_item` | `true` | bool | live | **owner** |
| `action_limiter.book_signing` | `true` | bool | live | **owner** |
| `action_limiter.chat` | `true` | bool | live | **owner** |
| `action_limiter.server_commands` | `true` | bool | live | **owner** |
| `action_limiter.respawn` | `true` | bool | live | **owner** |
| `action_limiter.items` | `[]` | item IDs, max 256 | live | **owner** |
| `chat_history.enabled` | `false` | bool | live | **owner** |
| `chat_history.seconds` | `300` | `1..=3600` s | live | **owner** |
| `chat_history.max` | `100` | `1..=1000` lines | live | **owner** |
| `chat_history.spectators` | `true` | bool | live | **owner** |
| `coord_obf.mode` | `"off"` | `"off"` \| `"constant"` | live (new clients) | **owner** |
| `coord_obf.offset_x` | `0` | multiple of 16 (hidden) | live (new clients) | **owner** (hidden) |
| `coord_obf.offset_z` | `0` | multiple of 16 (hidden) | live (new clients) | **owner** (hidden) |
| `coord_obf.owners` | `false` | bool | live (new clients) | **owner** |

### `attach.*`, `api.*`, `webhooks[]`

| Path | Default | Range / values | Apply | Edit |
|---|---|---|---|---|
| `attach.bind` | *(required if set)* | loopback/private `ip:port` unless `allow_public_bind` | restart | **owner** |
| `attach.client_auth` | `"online"` | `"online"` \| `"offline"` (loopback only) | restart | **owner** |
| `attach.allow` | `[]` | player UUIDs | live | cmd (`/pp whitelist`) |
| `attach.spectator_allow` | `[]` | player UUIDs | live | cmd (`/pp spectator whitelist`) |
| `attach.max_spectators` | `4` | `1..=16` | restart | **owner** |
| `attach.allow_public_bind` | `false` | bool | restart | **owner** |
| `attach.commands` | `["status","chambers","pulls","esp","killaura","autoeat","autototem","settings"]` | valid bot command words | live | **owner** |
| `attach.chat_prefix` | `"!"` | 0–3 chars, no whitespace/`/`/`§` | live | **owner** |
| `attach.refresh` | `"on"` | `"on"` \| `"off"` | restart | **owner** |
| `attach.server_list.motd_game` | `"§8[§b{name}§8] §aIn game §8\| §7online §f{online}\n§7pilot: §f{pilot}"` | `{name}`, `{online}`, `{pilot}` | restart | **owner** |
| `attach.server_list.motd_queue` | `"§8[§b{name}§8] §eIn queue §f{position} §8\| §7ETA §f{eta}\n§7queued §f{queued} §8\| §7online §f{online}"` | `{position}`, `{eta}`, `{queued}`, `{online}`, `{name}`, `{pilot}` | restart | **owner** |
| `attach.server_list.motd_offline` | `"§8[§b{name}§8] §cOffline §8\| §7reconnecting"` | `{name}`, `{pilot}` | restart | **owner** |
| `attach.server_list.icon` | `"head"` | `"head"` \| `"none"` \| 64x64 PNG path | restart | **owner** |
| `api.enabled` | `false` | bool | restart | **owner** |
| `api.bind` | `"127.0.0.1:8095"` | loopback/Tailscale `ip:port` or `""` | restart | **owner** |
| `api.users` | `{}` | `{uuid: password}` (no empty passwords) | restart | cmd (`/pp apiuser`, secret) |
| `api.admin_password` | `""` | string | restart | **owner** (secret) |
| `api.peer_bind` | `""` | Tailscale `ip:port` or `""` | restart | **owner** |
| `api.peer_password` | `""` | >= 16 chars (requires `peer_bind`) | restart | **owner** (secret) |
| `api.allow_public_bind` | `false` | bool | restart | **owner** |
| `webhooks[]` | `[]` | `{url, format: "json"\|"discord", events: [], coords: false, mention: ""}` (max 8) | live | cmd (`/pp webhook`, secret) |

### `chat.*`

| Path | Default | Range / values | Apply | Edit |
|---|---|---|---|---|
| `chat.public_commands` | `false` | bool | live | pilot |
| `chat.public_system_chat` | `false` | bool | live | pilot |
| `chat.strict` | `false` | bool | live | pilot |
| `chat.unknown_label` | `"nearest"` | `"nearest"` \| `"refuse"` | live | pilot |
| `chat.prefix` | `""` | no whitespace | live | pilot |
| `chat.reply_to` | `"whisper"` | compat (`"whisper"`/`"same"`/`"public"`; replies always whisper) | live | pilot |
| `chat.notify_to` | `"whisper"` | compat (public pull success replies globally) | live | pilot |
| `chat.whisper_format` | `"/msg {player} {message}"` | `{player}`, `{message}`; no ctrl/`§` | live | pilot |
| `chat.public_format` | `"{player}, {message}"` | `{message}`, opt `{player}`; no leading `/`, ctrl/`§` | live | pilot |
| `chat.anti_spam.enabled` | `true` | bool | live | pilot |
| `chat.anti_spam.length` | `8` | `1..=64` | live | pilot |
| `chat.anti_spam.chars` | `"abcdefghijklmnopqrstuvwxyz0123456789"` | non-empty, no whitespace/ctrl/`§` | live | pilot |
| `chat.anti_spam.format` | `" [{}]"` | contains `{}` once, <= 32 chars, no ctrl/`§` | live | pilot |
| `chat.anti_spam.whispers` | `true` | bool | live | pilot |
| `chat.commands.pull` | `["pull","load","pearl","tp","teleport","warp","home"]` | single words, unique across lists | live | pilot |
| `chat.commands.label` | `["base","label","name","set"]` | single words, unique across lists | live | pilot |
| `chat.commands.forget` | `["forget"]` | single words, unique across lists | live | pilot |
| `chat.messages.saved` | `"pearl saved"` | template (`""` disables) | live | pilot |
| `chat.messages.limit_reached` | `"you already have {limit} pearls saved, not this one"` | `{limit}` | live | pilot |
| `chat.messages.on_my_way` | `"on my way ({label}), {left}"` | `{label}`, `{left}` | live | pilot |
| `chat.messages.queued` | `"queued #{place} ({label}), {left}"` | `{place}`, `{label}`, `{left}` | live | pilot |
| `chat.messages.pearls_none_left` | `"last pearl"` | template | live | pilot |
| `chat.messages.pearls_one_left` | `"1 pearl left"` | template | live | pilot |
| `chat.messages.pearls_left` | `"{count} pearls left"` | `{count}` | live | pilot |
| `chat.messages.labelled` | `"newest chamber named {label}"` | `{label}` | live | pilot |
| `chat.messages.no_chamber` | `"you own no pearl here"` | template | live | pilot |
| `chat.messages.bad_label` | `"a name is 1 to 32 letters, digits, - or _"` | template | live | pilot |
| `chat.messages.other_world` | `"your pearls are in another world"` | template | live | pilot |
| `chat.messages.away` | `"I'm away from the chambers, try again soon"` | template | live | pilot |
| `chat.messages.forgot` | `"forgot chamber {label}"` | `{label}` | live | pilot |
| `chat.messages.pearl_gone` | `"your pearl ({label}) is gone, throw a new one"` | `{label}` | live | pilot |
| `chat.messages.unknown_chamber` | `"you have no pearl by that name"` | template | live | pilot |
| `chat.messages.not_online` | `"you must be online"` | template | live | pilot |
| `chat.messages.busy` | `"busy"` | template | live | pilot |
| `chat.messages.pull_cooldown` | `"wait {seconds}s"` | unused compat | live | pilot |
| `chat.messages.already_queued` | `"already queued"` | template | live | pilot |
| `chat.messages.queue_full` | `"queue full, try later"` | template | live | pilot |
| `chat.messages.reply_cooldown` | `"cooldown {seconds}s"` | unused compat | live | pilot |
| `chat.messages.pulled` | `"pulled"` | template | live | pilot |
| `chat.messages.pulled_unseen` | `"your pearl went, but I didn't see you arrive"` | template | live | pilot |
| `chat.messages.pulled_public` | `""` | `{player}` (empty = off) | live | pilot |
| `chat.messages.public_after_pull_delay_s` | `0.0` | `0..=3600` s | live | pilot |
| `chat.messages.failed` | `"failed: {reason}"` | `{reason}` | live | pilot |
| `chat.messages.restarting` | `"pull cancelled: the bot is restarting, ask again"` | template | live | pilot |
| `chat.messages.reasons.owner_offline` | `"you went offline"` | string | live | pilot |
| `chat.messages.reasons.unreachable` | `"can't reach your chamber"` | string | live | pilot |
| `chat.messages.reasons.pearl_missing` | `"pearl gone"` | string | live | pilot |
| `chat.messages.reasons.disconnected` | `"I lost the connection, try again"` | string | live | pilot |
| `chat.messages.reasons.flipped` | `"trapdoor flipped, pearl didn't go"` | string | live | pilot |
| `chat.messages.reasons.no_change` | `"trapdoor didn't respond, ask an admin"` | string | live | pilot |
| `chat.messages.reasons.stuck` | `"server didn't answer in time"` | string | live | pilot |
| `chat.messages.reasons.owner_left` | `"you left"` | string | live | pilot |
| `chat.messages.reasons.attached` | `"bot is being controlled"` | string | live | pilot |
| `chat.messages.reasons.expired` | `"you didn't rejoin in time"` | string | live | pilot |
| `chat.messages.reasons.standby_expired` | `"your standby ran out"` | string | live | pilot |
| `chat.messages.reasons.cancelled` | `"cancelled"` | string | live | pilot |

---

## CLI, HTTP API & webhook events

### CLI

```sh
pearl_puller [config.json]           # run bot
pearl_puller [config.json] --check   # validate config + chambers file and exit
pearl_puller [config.json] --login   # Microsoft device-code login, cache token, and exit
```

### HTTP API routes

| Auth | Route | Purpose |
|---|---|---|
| Player | `POST /pull[?label=L&wait=0]` | Pull chamber (`wait=0` returns 202) |
| Player | `POST /arm[?label=L]` | Armed pull (120 s; extends on repeat) |
| Player | `POST /standby[?label=L]` | Hold at chamber without pulling (120 s; extends on repeat) |
| Player | `POST /cancel` | Cancel own armed pull or standby |
| Player | `GET /status` | Bot & caller's pull status |
| Player | `GET /chambers` | Caller's chambers (labels & `seen_at` only) |
| Player | `POST /detach` | Disconnect attached pilot |
| Peer (`peer_bind`) | `GET /info`, `GET /status?player=UUID`, `GET /chambers?player=UUID`, `POST /pull\|arm\|standby?player=UUID[&name=N&label=L]`, `POST /cancel?player=UUID` | Hub routes (never wait, never leak coords) |
| Admin | `GET /status` | Full status (`connected`, `online_since`, `server_queue`, `position`, `health`, etc.) |
| Admin | `GET /chambers` | Every chamber |
| Admin | `GET /chat?after=N` | Recent chat & console command output |
| Admin | `POST /chat` | Send chat or run `/pp ...` / `!...` as owner |
| Admin | `POST /connect` | Rejoin now (clears parked/autolog `"never"`) |
| Admin | `POST /disconnect` | Save chambers, leave, stay offline (or cancel pending rejoin) |
| Admin | `POST /base_name` | Set base name (`off` clears) |

### Webhook events (21)

`connected`, `disconnected`, `pull_queued`, `pull_done`, `pull_failed`, `chamber_added`, `chamber_forgotten`, `attached`, `detached`, `spectator`, `player_entered`, `player_left`, `auto_disconnect`, `death`, `totem_pop`, `no_totems`, `no_food`, `stalk`, `queue_warning`, `session_limit`, `test`.
