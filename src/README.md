# pearl_puller

A bot that waits next to your stasis chambers and pulls your ender pearl when you ask, so
you teleport back to it from anywhere.

```sh
cargo run --example pearl_puller -- config.json
```

To turn ZenithProxy pearl bots on a VPS into Dripleaf pearl pullers, see
[Installing on a VPS](#installing-on-a-vps). To watch them, see
[The admin screen](#the-admin-screen).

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
  The API does the same. The hub (`--hub`) still needs the exact label. With
  `chat.unknown_label: "refuse"` the bot instead says `messages.unknown_chamber` and pulls nothing.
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
imported one (the installer writes them from ZenithProxy's pearl loader). The first pearl
the bot sees settle at its trapdoor without a known thrower becomes its pearl.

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

## HTTP API, hub and webhooks

With `api.enabled` the bot has an HTTP API for pulling, arming, standby, cancel and status.
Players log in with HTTP Basic auth. [API.md](API.md) has the endpoints, errors, limits,
the multi-bot hub and the webhook events. Browsers are refused, and `api.bind` must be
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

## Installing on a VPS

`vps/` has a setup program that turns the ZenithProxy pearl bots on a Linux VPS into
Dripleaf pearl pullers (or adds new ones), and `dripleaf`, an admin screen to watch and
control them. Both need Python 3.8 or newer and only the standard library. Run as root:

```sh
curl -fsSL https://raw.githubusercontent.com/CaptainParis/dripleaf/main/azalea/examples/pearl_puller/vps/install.sh | sudo sh
```

For each bot it asks a few questions (Enter takes the suggestion): name, where it stands, who
may use it, a Discord webhook. A wrong answer is asked again with the reason (coordinates
that aren't three numbers or a height outside -64..320, a bad server address, a link that
isn't a Discord webhook, a player name Mojang doesn't know, a name already taken). It shows
each bot's answers with "Is this right?", then lists every bot ("Go ahead?") before changing
anything. Answering no lets you change a bot or stop with nothing done. Then, per bot:

1. It finds ZenithProxy in `/root`, `/home`, `/opt`, `/srv` and Docker containers of
   `ghcr.io/rfresh2/zenithproxy` (`--search DIR` for other places): any folder whose
   `config.json` is ZenithProxy's. It shows how each one runs (systemd, Docker, pm2, tmux,
   screen or a plain terminal, and any `@reboot` cron line).
2. It takes these settings from ZenithProxy's `config.json`:
   - The account: `authentication.accountType` `offline` stays offline
     (`authentication.username`). Every other type becomes `"auth": "microsoft"`.
   - The server (`client.server.address` and `port`).
   - The whitelist (`server.extra.whitelist.whitelist[].uuid`, if enabled; it asks first).
   - The pearl loader's pearls (`client.extra.pearlLoader.pearls`, each `{id, x, y, z}`).
     `id` is the owner's player name, and `Name-label` becomes that player's chamber with
     that label. Names on ZenithProxy's own player lists (whitelist, friends) are taken as
     they are. Any other name is used only after you confirm it, because an id like `base`
     could be a stranger's account (`--yes` skips them). Names are looked up with the
     offline-mode UUID for offline accounts, else Mojang. The pearls become imported
     chambers in `chambers.json` (see [Setting up a chamber](#setting-up-a-chamber)).
     ZenithProxy stores the block it clicks, so a pearl behind a lever or button is dropped
     once the bot sees it isn't a trapdoor.
   - Any Discord webhook URL in the config or the container's environment, as
     `{"format": "discord"}` webhooks. ZenithProxy has none itself, so it asks for one.
   - The home. ZenithProxy saves none, so it offers a waypoint called home, stash, base or
     similar, or else where the bot logs in.

   Every generated config has `chat.public_commands: false` and whispers all answers
   (`reply_to` and `notify_to` `"whisper"`). Bots that had Pearl+ get public commands and
   plain `<Name>` lines on, with the words `load` and `pull` only. The API listens on
   `127.0.0.1` from port 8095 up, with a random `admin_password` (the port is picked so its
   peer port, 100 higher, is free too, for `--hub`). There is no `supplies` section; add
   `supplies.barrel` later with `e` in `sudo dripleaf` if you want restocking (see
   [Supplies](#supplies)).

   If ZenithProxy's own server was on with a whitelist and the account is a Microsoft one,
   it asks whether to keep that. If yes, the config gets an `attach` section on ZenithProxy's
   port (`0.0.0.0`, `allow_public_bind`, `client_auth` `online`) so the whitelisted players
   can log in as the bot with a 1.21.4 client (see [Attach](#attach)). A ZenithProxy that let
   anyone in gets none.
3. It backs up ZenithProxy's settings once to `/opt/dripleaf/backups/`: the files at the top
   of its folder (up to 20 MB each) and `plugins/`, not its program, logs or replays.
4. It signs in a Microsoft account (`pearl_puller --login`): it shows a link and waits while
   you sign in on any device. This happens before ZenithProxy stops, so the account is
   offline for seconds only.
5. It stops ZenithProxy and keeps it stopped:
   - `systemctl disable --now` (units that point at its folder, and the unit its processes
     run in)
   - `docker update --restart=no` and `docker stop`
   - `pm2 stop` and `pm2 save` (as the user pm2 runs as)
   - the `@reboot` cron line commented out (the crontab is backed up first)
   - SIGTERM, then SIGKILL after 30 s, to ZenithProxy's own processes: its program, and
     java, python or a shell running its launcher, plus what they started

   It then watches for 15 s that nothing starts it again. It leaves alone an editor, `less`
   or `tail` open in the folder, tmux and screen sessions, SSH logins and shells. Nothing in
   ZenithProxy's folder is deleted or edited.
6. It starts the bot as `dripleaf-NAME.service` (user `dripleaf`, `Restart=always`, its
   folder the only writable one) and checks that it gets online. If it doesn't within 45 s,
   it shows the relevant log lines and what they likely mean (an address that doesn't exist,
   nothing answering on that port, a ban, a whitelist, a sign-in that isn't accepted, the
   account playing elsewhere), offers to change the server address, restarts the bot and
   checks again.

At the end it checks every bot (also any time with `sudo dripleaf-setup --verify`): running,
starting at boot, on its server (or in its queue), and its old ZenithProxy still stopped. It
says what to do for any that isn't.

The program comes from the newest `pearl-puller-v*` GitHub release
(`pearl_puller-ARCH-linux.tar.gz` with a `.sha256`, built by
`.github/workflows/pearl-puller-release.yml`). It is tried once before it's installed,
since it needs glibc 2.35 (Ubuntu 22.04, Debian 12) or newer. Without a usable download
(older glibc, another architecture), the setup installs Rust (rustup, in
`/opt/dripleaf/rust`) and builds that release's source, with temporary swap space on servers
under 4 GB. `install.sh` takes the setup from the same release, so the setup never writes
config the program doesn't know. With `--from-source`, or `DRIPLEAF_REF` set to a branch
other than `main`, everything comes from that branch and is built here. Everything lives in
`/opt/dripleaf`: `bin/`, `bots/NAME/` (config, chambers, Microsoft token), `backups/`,
`state.json`.

You can stop the setup and run it again. Each step checks what's done (backups have a
`.complete` marker, existing configs are kept, imported chambers aren't added twice), and an
interrupted run carries on with the same bot names. If a ZenithProxy is running again after
the move, it offers to stop it.

```sh
sudo dripleaf-setup                # find ZenithProxy bots and move them
sudo dripleaf-setup --add          # a new bot, from a few questions
sudo dripleaf-setup --login NAME   # sign a bot in to Microsoft again
sudo dripleaf-setup --update       # the newest dripleaf and program (see Updates)
sudo dripleaf-setup --auto-update on   # update by itself once a day (off: stop)
dripleaf-setup --dry-run --yes     # show everything it would do, change nothing
```

To go back, run `sudo systemctl disable --now dripleaf-NAME` and start ZenithProxy the way
you did before. Its folder is as it was.

### Updates

`sudo dripleaf-setup --update` (or `u`, `u` in `sudo dripleaf`):

1. Finds the newest `pearl-puller-v*` release of the repository it was installed from
   (`state.json`; drafts and prereleases don't count).
2. Downloads `dripleaf_setup.py` and `dripleaf_tui.py` from that release's tag, checks they
   are whole Python, and replaces the installed ones. If the setup changed, the new one
   carries on. If the admin screen changed, it restarts itself.
3. Replaces the pearl puller program if that release isn't the installed one (the version,
   a release tag, `git:COMMIT` or `file:SHA256`, is in `state.json`). A system the download
   doesn't run on builds the release's source instead. Installed from a branch, it follows
   the branch's newest commit and builds it.
4. Restarts the bots still on the old program, each only once it isn't pulling and has no
   one waiting or attached (up to 10 minutes; a bot still busy is restarted by the next
   update). A bot the server made wait in a queue (2b2t without priority) would wait again,
   so the automatic update never restarts it and `--update` asks first (default no). The
   admin screen's top line names such bots until you restart them with `r`.

Each bot is its own process, so adding an account (`a` in the admin screen, or `--add`)
starts only the new one. The others keep their place in the queue.

`--auto-update on` adds `dripleaf-update.timer`. It runs `dripleaf-setup --update --auto`
once a day (at a random time within two hours of midnight, or at boot if a day was missed),
asks nothing, and logs to `journalctl -u dripleaf-update`. The first setup offers to turn it
on. Only one setup runs at a time (`/opt/dripleaf/.setup.lock`). If GitHub doesn't answer or a
download fails, an update keeps what's installed and tries again next time. It never falls
back to building for that.

### Testing the installer

`vps/tests/fake_zenith.py DIR` makes a fake server with two ZenithProxy installs (one
offline with a whitelist, pearls, a waypoint and an `@reboot` line; one Microsoft with a
webhook and a systemd unit). `--root DIR` runs the setup inside it. Files go under `DIR`, and
system commands (`systemctl`, `kill`, `docker`, `useradd`) are only printed.

```sh
python3 vps/tests/fake_zenith.py /tmp/fakevps
python3 vps/dripleaf_setup.py --root /tmp/fakevps --dry-run --yes --no-network
python3 vps/dripleaf_setup.py --root /tmp/fakevps --yes --no-network --binary path/to/pearl_puller
```

`vps/tests/fake_vps/run.sh PATH/TO/pearl_puller` runs it with real systemd. It starts a
throwaway Ubuntu 24.04 container (Docker, systemd inside) with five running ZenithProxy
installs set up the awkward ways: tmux with a cron line, a systemd unit, a unit running a
wrapper script, a restart loop in screen, an editor and `tail -f` open in a ZenithProxy
folder. Then run `docker exec -it dripleaf-vps python3 /src/dripleaf_setup.py --binary
/root/pearl_puller` and `docker exec -it dripleaf-vps dripleaf`. The fake bots are offline
accounts on `127.0.0.1:25565` (a local test server).

`python3 -m unittest discover -s vps/tests` runs the setup (in test mode), hub and admin
screen tests. None of them uses the network.

## The admin screen

```text
 dripleaf 2/3 online                                          21:31:10
──────────────────────────────────────────────────────────────────────
   BOT            STATE     QUEUE CHMBR PEARLS  FOOD  LAST PULL
   stevebot       ○ stopped     -     -      -     -
 > zenbot         ● online      0     1     16    16  pulled Alice 2m ago
   testworld      ● online      0     0      -     -  no pulls yet (limited view)
──────────────────────────────────────────────────────────────────────
 s start  x stop  r restart  l logs  e edit  t texts  m sign in  a add bot  u update  q quit
```

`sudo dripleaf` shows every bot in `/opt/dripleaf/bots`, refreshed every 2 seconds: state
(online, joining, starting, stopped, crashed, attached, or sign-in when a Microsoft login
needs renewing), queue, chambers, pearls and food carried, and the last pull or failure. The
numbers come from the bot's API with the admin login (`GET /status`, `GET /chambers`). A bot
without `admin_password` is read with its first player login (fewer numbers). The state comes
from systemd.

Arrows, `j`/`k` or `1`-`9` pick a bot. Keys:

- `Enter` (or `i`): info. State, player and position, account, server, API address and port,
  admin login (`p` shows the password), attach address, home, whitelist, chat mode,
  webhooks, chambers, pulls, systemd unit (PID, start time, boot, restarts), program
  version, folder, config path, source ZenithProxy. From there: `c` `l` `e` `t` `r`, `Esc`
  back.
- `c`: console. Live chat the bot sees (last 300 lines, each cut at 1024 bytes) and an input
  line. Enter sends it as the bot, `/cmd` runs a command (`/msg Name hi`). Needs the admin
  login. `Esc` goes back.
- `s` start, `x` stop (asks), `r` restart (asks if the bot queued).
- `l` log (`journalctl -f`, Ctrl+C back).
- `e` config in `$EDITOR` (nano), checked with `pearl_puller --check` before saving, then
  offers a restart.
- `t` chat texts (`chat.messages`): Enter alone keeps, `off` disables, `d` default.
- `m` Microsoft login, `a` add bot, `u` update (`u` now, `a` auto-update on/off), `q` quit.

The top line shows `update: ... (u)` when newer tools or program exist, the names of bots
still on the old program, or `auto-update on`.

Narrower than 72 columns, each bot takes two lines (`q0 c1 p16 f16`) and the keys wrap, so
it fits a phone in Termux (40 columns). `dripleaf --once` prints the same as plain text.

Both programs are Python 3.8+ with only the standard library and curses. Python 3 is on
nearly every VPS image (the installer adds it if not) and in Termux (`pkg install python`),
so nothing needs compiling or pip. The install is two files.

## Releases

Installs and the updater take the program from GitHub releases tagged `pearl-puller-v*`. To
make one, tag a commit on `main` and push the tag:

```sh
git tag pearl-puller-v0.2.0
git push origin pearl-puller-v0.2.0
```

`.github/workflows/pearl-puller-release.yml` then builds the program for x86_64 and aarch64
Linux on Ubuntu 22.04 (so it runs on glibc 2.35 and newer), checks that it starts, and
uploads `pearl_puller-ARCH-linux.tar.gz` with its `.sha256`. The release is a draft until
both builds have uploaded, so the updater never picks up a release without the program.
VPSes with auto-update on install it within a day. Bots restart when they're idle.

## Combat hooks

`combat.rs` has a `Combat` trait the bot asks before walking, before each click, every tick
during a job, and when the server says the bot was hit. It answers `Go`, `Pause` or `Abort`.
The example ships `NoCombat`, which always says go. Put your own in `State::combat`. Paused
time still counts toward the 30 second click limit and the job deadline, and an abort fails
the pull.

The example uses an offline-mode account. See the other examples for Microsoft accounts.

## Credits

Design inspired by ShaysBot's auto pearl (MIT) and PearlPlus.
