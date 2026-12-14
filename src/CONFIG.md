# pearl_puller config

Config file and chat settings for [pearl_puller](README.md).

## Config file

A JSON file, every field optional:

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
  "chambers_file": "chambers.json",
  "drop_pearls": 1,
  "pearl_limit": 10,
  "anti_afk": { "enabled": true, "every_s": 60 },
  "auto_look": { "enabled": true, "range": 12.0 },
  "auto_totem": true,
  "auto_kill": { "enabled": false, "range": 3.5, "mobs": [], "skip_named": true },
  "supplies": {
    "barrel": [104, 64, -20],
    "keep_pearls": 16,
    "keep_food": 16,
    "eat_below": 14,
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
      "enabled": false,
      "length": 8,
      "chars": "abcdefghijklmnopqrstuvwxyz0123456789",
      "format": " [{}]",
      "whispers": true
    },
    "commands": {
      "pull": ["pull", "load", "pearl", "tp", "teleport", "warp", "home"],
      "label": ["label", "name", "set"],
      "forget": ["forget"]
    },
    "messages": {
      "saved": "pearl saved",
      "on_my_way": "on my way, {left}",
      "failed": "failed: {reason}",
      "reasons": { "stuck": "the server is lagging, try again" }
    }
  }
}
```

- `auth_cache`, `chambers_file`: file names inside the bot's folder (no absolute paths, no
  `..`).
- `auth`: `offline` (default; `account` is the name) or `microsoft` (`account` is the
  account's email, used only to tell cached logins apart). A Microsoft login is cached in
  `auth_cache` and refreshed automatically. Run `pearl_puller config.json --login` once to
  log in: it prints a link and a code to enter at microsoft.com/link, then exits. If the
  cached login stops working, the bot prints the same link in its log and waits.
  `--check` only checks the config and the chambers file.
- `home`: where the bot waits and walks back to after a pull. Without it, home is where the
  bot stands when it first goes out to pull, once it stands near one of its chambers. It is
  not the spawn point: on a server with a queue, like 2b2t, that is the queue. A `home`
  more than 100 blocks (in x or z) from that spot and from every chamber is replaced by that
  spot, with a log line, because the bot would walk off after each pull.
- `whitelist`: player UUIDs. If not empty, only these players may use the bot. Everyone can
  only ever pull their own chambers. Someone not on it gets no answer at all, not even
  `pearl saved`. The log says so (`... but they aren't on the whitelist`, `ignored a
  command from ...`). The list controls only who may use the bot, not who joins anything.
- `cooldown_s`: per-player time between answers of the same kind, in wall-clock time (it
  runs on while the bot is offline). Pulls have no cooldown. Maximum 86400, as for `anti_afk.every_s` and
  `supplies.restock_every_s`.
- `queue_cap` (1 to 256, default 8): jobs waiting at once.
- `reach` (over 0, at most 6, default 4.5, vanilla's block reach): how close the bot's eyes
  get to a trapdoor or barrel. A chamber already in reach is clicked without a step, so
  park `home` within 4.5 blocks of your chambers for the fastest pulls.
- `max_clicks` (1 to 4, default 4): clicks per pull. The bot clicks again only after the
  server has acked the last click and the trapdoor it reports still hasn't moved 10 server
  ticks later, so a lagging server never gets a second click that would shut the trapdoor
  again. Server time arrives only every 20 ticks and counting starts at the first update
  after the ack, so a retry comes 20 to 40 server ticks after the ack.
- `drop_pearls`: pearls the bot drops to you after a pull, so you can stash a new one right
  away. 0 drops none. Skipped when another pull is waiting, so that one starts at once.
- `supplies`: see [Supplies](README.md#supplies).
- `pearl_limit`: chambers one player may have (0 is no limit). A pearl past the limit isn't
  saved and its owner is told.
- `anti_afk`, `auto_look`, `auto_totem`, `auto_kill`: see [Between pulls](README.md#between-pulls).
- `verify_ticks`: server ticks to wait for the pearl once the trapdoor flipped, counted from
  the server's time updates, not the bot's clock. After 30 seconds the bot gives up and
  tells you it's stuck.
- `api`: see [API.md](API.md). `bind` may be empty if `peer_bind` is set; both empty is an
  error. `peer_password` needs `peer_bind`.
- `chat`: see [Chat](#chat).

Errors name the config file. Old keys `public_chat`, `saved_message` and `chat.reply_public`
still load, mapped to `chat.public_commands`, `chat.messages.saved` and `chat.reply_to`,
with a warning at startup.

## Chat

- `public_commands`: also take commands from public chat, like `load base`. Only signed-in
  player chat counts (a chat packet that carries the sender's UUID, checked against the
  name). `/say`, server broadcasts and plugin-formatted chat that arrives as a system
  message are ignored, so nobody can pass as you. Use it only on servers where display
  names can't be faked. Only `pull` commands work in public chat. Without a `prefix`, any
  line that starts with a pull word (`home`, `tp`) is a command, and the bot warns at startup.
- `public_system_chat`: on servers that send public chat as plain `<Name> text` lines
  instead of signed player chat (2b2t does), also take those (`<Name> text` or `<[Rank] Name> text`), with the name looked up in
  the tab list. ZenithProxy's Pearl+ plugin does the same. Off by default, because a server
  or plugin message, a nickname or a chat bridge showing `<Name>` passes as that player
  (who can still only load their own pearls). Use it only where public chat isn't signed
  and names can't be changed. dripleaf-setup turns it on for bots that had Pearl+.
- `strict` (default `false`): words after `word [label]` are ignored, by whisper and in
  public, so players can add random text to get past a repeated-message filter:
  `load crew xk3j9` pulls with the label `crew`, as Pearl+ does. In public chat `load it up`
  is a pull too. `true` takes only commands that are exactly `word [label]`.
- `unknown_label`: what `load <word>` does when the word names none of your chambers.
  `"nearest"` (default) pulls your nearest. `"refuse"` answers with `messages.unknown_chamber`
  and pulls nothing, like Pearl+ with an unassigned keyword; then a pull needs a label you
  have (a bare `load` still pulls the nearest).
- `prefix`: a public command must start with this, for example `"!"` for `!load base`.
  Whispers never need it. No spaces.
- `reply_to`: where answers to commands go. `"whisper"` (default) always whispers, even for
  a command said in public chat. `"same"` answers where the command came from. `"public"`
  always answers in public chat.
- `notify_to`: where unprompted messages go (pearl saved, pull done or failed, pearl limit).
  `"whisper"` (default), `"public"`, or `"same"`, which follows the player's last command
  and whispers if they haven't sent one yet (so one player can get some messages by whisper
  and some in public).
- `whisper_format`: how the bot whispers. A command with `{player}` and `{message}`, for
  example `"/w {player} {message}"` or `"/tell {player} {message}"` for servers where `/msg`
  is taken.
- `public_format`: how a public answer looks. It must contain `{message}` and may contain
  `{player}`.
- `anti_spam`: appends a random tag to every line the bot sends, so a server's
  repeated-message filter doesn't block it. `length` (1 to 64) characters are picked from
  `chars` and put where `{}` is in `format` (exactly one `{}`). For example `" [{}]"` gives
  `on my way [mrqtl7b71hj4]`. `whispers`: tag whispers too. Lines are cut to 256
  characters, keeping the tag.
- `commands`: the words for each command. Single words without spaces; no word in two
  lists. Matching ignores case.
- `messages`: every line the bot says. Set only the ones you want to change; `""` turns that
  message off. Placeholders in braces are filled in:

  | key | default | placeholders |
  |---|---|---|
  | `saved` | pearl saved | |
  | `limit_reached` | you already have {limit} pearls saved, not this one | `{limit}` |
  | `on_my_way` | on my way, {left} | `{left}` |
  | `queued` | queued #{place}, {left} | `{place}`, `{left}` |
  | `pearls_none_left` | last pearl | |
  | `pearls_one_left` | 1 pearl left | |
  | `pearls_left` | {count} pearls left | `{count}` |
  | `labelled` | newest chamber named {label} | `{label}` |
  | `no_chamber` | you own no pearl here | |
  | `other_world` | your pearls are in another world | |
  | `bad_label` | a name is 1 to 32 letters, digits, - or _ | |
  | `forgot` | forgot chamber {label} | `{label}` |
  | `unknown_chamber` | you have no pearl by that name (`forget`, and `load` with `unknown_label: "refuse"`) | |
  | `not_online` | you must be online | |
  | `busy` | busy | |
  | `pull_cooldown` | (unused: pulls have no cooldown) | |
  | `already_queued` | already queued | |
  | `queue_full` | queue full, try later | |
  | `reply_cooldown` | (unused: no answer inside `cooldown_s`) | |
  | `pulled` | pulled | |
  | `pulled_public` | (empty: off) said in public chat after a pull worked, e.g. `Member of divinity has been pulled!` | `{player}` |
  | `public_after_pull_delay_s` | 0 (seconds, 0 to 3600) wait before saying `pulled_public`; dropped if the bot disconnects meanwhile | |
  | `failed` | failed: {reason} | `{reason}` |

  `{left}` is one of the three `pearls_*` lines. `{reason}` comes from `messages.reasons`:
  `owner_offline`, `unreachable`, `pearl_missing`, `disconnected`, `flipped`, `no_change`,
  `stuck`, `combat`, `owner_left`, `attached`, `expired`, `standby_expired` (a standby nobody fired), `cancelled` (a cancel
  isn't whispered, since you asked for it). The HTTP API and webhooks ignore `messages` and
  use the default English text in `message`. Scripts should go by the `reason` keys, not
  this text.
