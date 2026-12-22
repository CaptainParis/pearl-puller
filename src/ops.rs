//! What the pilot's commands do beyond the settings: owners, webhooks,
//! API users, restart and reconnect, chat, the inventory, the tab list and
//! the watch lists (`ignore`, `stalk`, `queuewarning`, `sessionlimit`,
//! `tasks`). The parts that decide something are plain functions.

use std::collections::{HashMap, HashSet};

use azalea::{
    entity::inventory::Inventory,
    prelude::*,
    protocol::packets::game::{ServerboundClientCommand, s_client_command::Action},
};
use azalea_inventory::{
    ItemStack,
    operations::{SwapClick, ThrowClick},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Inner, State, admin, attach_active,
    config::Config,
    pilot::{Inv, Rotation, Who},
    settings,
    station::Station,
    watch::{self, Task, TaskEvent, When},
    webhook::{Format, Kind, WebhookConfig},
};

/// The exit code of `restart`: not 0, so a unit with `Restart=on-failure`
/// starts the bot again too (`Restart=always`, the one Dripleaf writes,
/// restarts on any exit).
pub const RESTART_EXIT: i32 = 75;

/// Most webhooks one can add in game.
pub const MAX_WEBHOOKS: usize = 8;

/// The longest line `say` sends (Minecraft's chat limit).
const MAX_SAY: usize = 256;

pub fn say(text: impl std::fmt::Display) -> Vec<String> {
    vec![format!("§b[pp] §f{text}")]
}

pub fn err(text: impl std::fmt::Display) -> Vec<String> {
    vec![format!("§b[pp] §c{text}")]
}

pub fn owners_only() -> Vec<String> {
    err("only an owner may do that (/pp owner)")
}

pub fn spectators_read_only() -> Vec<String> {
    err("spectators may only look: /pp swap takes control if you may drive")
}

// owners

/// A player by name or UUID, and a player's name.
pub type Lookup<'a> = &'a dyn Fn(&Inner, &str) -> Option<Uuid>;
pub type NameOf<'a> = &'a dyn Fn(Uuid) -> Option<String>;

/// `/pp owner [list|add <name>|rm <name>]`.
pub fn owner(
    bot: &Client,
    state: &State,
    inner: &mut crate::Guard<'_>,
    who: Who,
    args: &[String],
) -> Vec<String> {
    owner_with(
        state,
        inner,
        who,
        args,
        &|i, w| admin::player(bot, i, w),
        &|u| crate::pull::name_of(bot, u),
    )
}

pub fn owner_with(
    state: &State,
    inner: &mut crate::Guard<'_>,
    who: Who,
    args: &[String],
    lookup: Lookup,
    name_of: NameOf,
) -> Vec<String> {
    let cfg = state.cfg();
    let now = crate::owner::owners(&inner.station, &cfg, &inner.attach_allow);
    let verb = args.first().map(|a| a.to_lowercase());
    match (verb.as_deref(), args.get(1)) {
        (None | Some("list"), None) => {
            if now.is_empty() {
                return say("no owner yet: the first player allowed to attach who attaches is it");
            }
            let names: Vec<String> = now
                .iter()
                .map(|u| name_of(*u).unwrap_or_else(|| u.to_string()))
                .collect();
            vec![
                format!("§b[pp] §fowners §7({})", names.len()),
                format!("§f{}", names.join(", ")),
            ]
        }
        (Some(v), Some(name)) if args.len() == 2 && edit_verb(v).is_some() => {
            if !who.owner {
                return err("only an owner may change the owners");
            }
            let Some(player) = lookup(inner, name) else {
                return err(format!("{name} isn't online here: use their UUID"));
            };
            let add = edit_verb(v).unwrap_or(false);
            let next = if add {
                crate::owner::added(&now, player)
            } else {
                crate::owner::removed(&now, player)
            };
            let list = match next {
                Ok(Some(list)) => list,
                Ok(None) => {
                    return say(format!(
                        "{name} {} an owner",
                        if add { "is already" } else { "isn't" }
                    ));
                }
                Err(e) => return err(e.text()),
            };
            let mut next = inner.station.clone();
            next.owners = Some(list);
            if let Err(e) = admin::commit(state, inner, next) {
                return err(e);
            }
            println!("owner {} {player}", if add { "added" } else { "removed" });
            crate::guest::sync(state, inner, Some(&cfg), &cfg);
            let mut lines = say(format!(
                "{name} {} an owner",
                if add { "is now" } else { "is no longer" }
            ));
            if add && !inner.attach_allow.contains(&player) {
                lines.push("§7they can't attach yet: §b/pp whitelist add".to_owned());
            }
            lines
        }
        _ => err("use /pp owner [list|add <name>|rm <name>]"),
    }
}

// webhooks

/// A webhook command, parsed.
#[derive(Debug, PartialEq)]
pub enum HookCmd {
    List,
    Add(AddHook),
    Rm(usize),
    Set(usize, HookField),
    Test(usize),
    /// Back to config.json's webhooks.
    Reset,
}

/// What `webhook add` was given. No Debug of the URL: it is a secret.
#[derive(PartialEq)]
pub struct AddHook(pub WebhookConfig);

impl std::fmt::Debug for AddHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AddHook(..)")
    }
}

#[derive(Debug, PartialEq)]
pub enum HookField {
    Events(Vec<Kind>),
    Coords(bool),
    Mention(String),
    Format(Format),
}

fn switch(w: &str) -> Option<bool> {
    match w.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" => Some(true),
        "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn format_of(w: &str) -> Result<Format, String> {
    match w.to_ascii_lowercase().as_str() {
        "json" => Ok(Format::Json),
        "discord" => Ok(Format::Discord),
        _ => Err("the format is discord or json".to_owned()),
    }
}

fn events_of(text: &str) -> Result<Vec<Kind>, String> {
    // an empty list means every event: only "all" says that
    if text.eq_ignore_ascii_case("all") {
        return Ok(Vec::new());
    }
    if text.eq_ignore_ascii_case("none") {
        return Err("a webhook can't have no events: use all or a list, or remove it".to_owned());
    }
    let mut out = Vec::new();
    for word in text.split(',').filter(|w| !w.is_empty()) {
        let kind = Kind::parse(word)
            .ok_or_else(|| format!("no event {word}: {}", Kind::ALL.map(Kind::name).join(" ")))?;
        if !out.contains(&kind) {
            out.push(kind);
        }
    }
    if out.is_empty() {
        return Err("give the events: all or a list".to_owned());
    }
    Ok(out)
}

/// 1-based `n` as an index.
fn hook_index(w: &str) -> Option<usize> {
    w.parse::<usize>().ok().filter(|n| *n >= 1).map(|n| n - 1)
}

/// Whether `word` is an add or remove verb (`Some(true)` = add, `Some(false)` = remove).
pub(crate) fn edit_verb(word: &str) -> Option<bool> {
    match word {
        "add" => Some(true),
        "rm" | "remove" | "del" => Some(false),
        _ => None,
    }
}

/// Parse the words after `webhook`. Errors never hold the URL.
pub fn parse_webhook(args: &[String]) -> Result<HookCmd, String> {
    const USAGE: &str =
        "use /pp webhook [list|add <url> ...|rm <n>|test <n>|<n> <field> <value>] (help webhook)";
    let verb = args.first().map(|a| a.to_ascii_lowercase());
    match (verb.as_deref(), args.get(1..).unwrap_or(&[])) {
        (None, _) | (Some("list"), []) => Ok(HookCmd::List),
        (Some("reset"), []) => Ok(HookCmd::Reset),
        (Some("rm" | "remove" | "del"), [n]) => hook_index(n)
            .map(HookCmd::Rm)
            .ok_or_else(|| "give the webhook's number (/pp webhook list)".to_owned()),
        (Some("test"), [n]) => hook_index(n)
            .map(HookCmd::Test)
            .ok_or_else(|| "give the webhook's number (/pp webhook list)".to_owned()),
        (Some("add"), [url, rest @ ..]) => {
            let mut hook = WebhookConfig {
                url: url.clone(),
                format: Format::Json,
                events: Vec::new(),
                coords: false,
                mention: String::new(),
            };
            hook.check()?;
            let mut it = rest.iter();
            while let Some(key) = it.next() {
                let Some(value) = it.next() else {
                    return Err(USAGE.to_owned());
                };
                match key.to_ascii_lowercase().as_str() {
                    "format" => hook.format = format_of(value)?,
                    "events" | "event" => hook.events = events_of(value)?,
                    "coords" | "coordinates" => {
                        hook.coords = switch(value).ok_or("coords is on or off")?;
                    }
                    _ => return Err(USAGE.to_owned()),
                }
            }
            hook.check()?;
            Ok(HookCmd::Add(AddHook(hook)))
        }
        (Some(_), [field, value @ ..]) if !value.is_empty() => {
            let Some(i) = args.first().and_then(|n| hook_index(n)) else {
                return Err(USAGE.to_owned());
            };
            let text = value.join(" ");
            let field = match field.to_ascii_lowercase().as_str() {
                "events" | "event" => HookField::Events(events_of(&text)?),
                "coords" | "coordinates" => {
                    HookField::Coords(switch(&text).ok_or("coords is on or off")?)
                }
                "mention" => HookField::Mention(match text.to_ascii_lowercase().as_str() {
                    "off" | "none" => String::new(),
                    _ => text,
                }),
                "format" => HookField::Format(format_of(&text)?),
                _ => return Err(USAGE.to_owned()),
            };
            Ok(HookCmd::Set(i, field))
        }
        _ => Err(USAGE.to_owned()),
    }
}

/// `list` after an add, remove or field change; the message says what
/// happened. Never holds a URL.
pub fn apply_webhook(list: &[WebhookConfig], cmd: HookCmd) -> Result<Vec<WebhookConfig>, String> {
    let mut out = list.to_vec();
    match cmd {
        HookCmd::Add(AddHook(hook)) => {
            if out.len() >= MAX_WEBHOOKS {
                return Err(format!("at most {MAX_WEBHOOKS} webhooks"));
            }
            if out.iter().any(|h| h.url == hook.url) {
                return Err("that URL is already a webhook".to_owned());
            }
            out.push(hook);
        }
        HookCmd::Rm(i) => {
            if i >= out.len() {
                return Err(format!("no webhook {}", i + 1));
            }
            out.remove(i);
        }
        HookCmd::Set(i, field) => {
            let hook = out
                .get_mut(i)
                .ok_or_else(|| format!("no webhook {}", i + 1))?;
            match field {
                HookField::Events(e) => hook.events = e,
                HookField::Coords(c) => hook.coords = c,
                HookField::Mention(m) => hook.mention = m,
                HookField::Format(f) => hook.format = f,
            }
            hook.check()?;
        }
        HookCmd::List | HookCmd::Test(_) | HookCmd::Reset => {}
    }
    Ok(out)
}

/// One line per webhook: number, format, events, coords, mention. The URL
/// is only said to be set.
pub fn webhook_lines(list: &[WebhookConfig]) -> Vec<String> {
    if list.is_empty() {
        return say("no webhooks: /pp webhook add <url>");
    }
    let mut lines = vec![format!("§b[pp] §fwebhooks §7({})", list.len())];
    for (i, h) in list.iter().enumerate() {
        let events = if h.events.is_empty() {
            "all".to_owned()
        } else {
            h.events
                .iter()
                .map(|k| k.name())
                .collect::<Vec<_>>()
                .join(",")
        };
        let format = if h.format == Format::Discord {
            "discord"
        } else {
            "json"
        };
        let mention = if h.mention.trim().is_empty() {
            "-"
        } else {
            h.mention.as_str()
        };
        lines.push(format!(
            "§f{}. §7{format} events §f{events} §7coords §f{} §7mention §f{mention} §7url set",
            i + 1,
            if h.coords { "on" } else { "off" },
        ));
    }
    lines
}

/// `/pp webhook ...`: owners only (the caller checks).
pub fn webhook(bot_name: &str, state: &State, inner: &mut crate::Guard<'_>, args: &[String]) -> Vec<String> {
    let cmd = match parse_webhook(args) {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    match cmd {
        HookCmd::List => webhook_lines(&state.cfg().webhooks),
        HookCmd::Test(i) => {
            if state.hooks.send_test(i, bot_name.to_owned()) {
                say(format!("test event sent to webhook {}", i + 1))
            } else {
                err(format!("no webhook {}", i + 1))
            }
        }
        HookCmd::Reset => match settings::unset_raw(state, inner, settings::WEBHOOKS) {
            Ok(true) => say("webhooks are config.json's again"),
            Ok(false) => say("the webhooks aren't changed: they are config.json's"),
            Err(e) => err(e),
        },
        cmd => {
            let list = state.cfg().webhooks.clone();
            let next = match apply_webhook(&list, cmd) {
                Ok(n) => n,
                Err(e) => return err(e),
            };
            let value = serde_json::to_value(&next).unwrap_or(Value::Null);
            match settings::set_raw(state, inner, settings::WEBHOOKS, value) {
                Ok(()) => {
                    println!("webhooks changed ({} now)", next.len());
                    let mut lines = say("webhooks changed");
                    lines.extend(webhook_lines(&next));
                    lines
                }
                Err(e) => err(e),
            }
        }
    }
}

// API users

/// The users after adding or removing one: the `api.users` object with
/// `uuid` set to `password` (or removed, with `None`), under whatever
/// spelling of the UUID the file used.
pub fn users_after(current: &Value, uuid: Uuid, password: Option<&str>) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(o) = current.as_object() {
        for (k, v) in o {
            if k.parse::<Uuid>().ok() != Some(uuid) {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(p) = password {
        out.insert(uuid.to_string(), json!(p));
    }
    Value::Object(out)
}

/// The shortest API password set in game.
pub const MIN_PASSWORD: usize = 12;

/// `/pp apiuser add <name|uuid> <password>|rm <name|uuid>`: for the next
/// start. Nothing said back holds the password.
pub fn apiuser(bot: &Client, state: &State, inner: &mut crate::Guard<'_>, args: &[String]) -> Vec<String> {
    apiuser_with(state, inner, args, &|i, w| admin::player(bot, i, w))
}

pub fn apiuser_with(
    state: &State,
    inner: &mut crate::Guard<'_>,
    args: &[String],
    lookup: Lookup,
) -> Vec<String> {
    let verb = args.first().map(|a| a.to_lowercase());
    let (add, who, password) = match (verb.as_deref(), args.get(1), args.get(2), args.len()) {
        (None, ..) => {
            let n = merged_users(state, inner)
                .as_object()
                .map_or(0, serde_json::Map::len);
            return say(format!(
                "api users: {}",
                if n == 0 { "unset" } else { "set" }
            ));
        }
        (Some("add" | "set"), Some(who), Some(pw), 3) => (true, who, Some(pw.as_str())),
        (Some("rm" | "remove" | "del"), Some(who), None, 2) => (false, who, None),
        _ => return err("use /pp apiuser add <name|uuid> <password> | rm <name|uuid>"),
    };
    if let Some(pw) = password
        && !(MIN_PASSWORD..=128).contains(&pw.chars().count())
    {
        return err(format!("a password is {MIN_PASSWORD} to 128 characters"));
    }
    let Some(uuid) = lookup(inner, who) else {
        return err(format!("{who} isn't online here: use their UUID"));
    };
    let next = users_after(&merged_users(state, inner), uuid, password);
    match settings::set_raw(state, inner, "api.users", next) {
        Ok(()) => {
            println!("api user {} {uuid}", if add { "set" } else { "removed" });
            say(format!(
                "api user {who} {} §eapplies after a restart",
                if add { "set" } else { "removed" }
            ))
        }
        Err(e) => err(e),
    }
}

/// `api.users` as it will be at the next start.
fn merged_users(state: &State, inner: &Inner) -> Value {
    let base = state.base();
    let mut full = base.file.clone();
    settings::merge(&mut full, &Value::Object(inner.station.settings.clone()));
    settings::lookup(&full, "api.users")
        .cloned()
        .unwrap_or(Value::Null)
}

// the bot itself

/// `/pp restart`, said twice: stop so the service manager starts it again.
pub fn restart(bot: &Client, state: &State) -> Vec<String> {
    println!("restarting (asked in game)");
    tokio::spawn(crate::shutdown(bot.clone(), state.clone(), RESTART_EXIT));
    say("restarting: the service manager brings the bot back")
}

/// `/pp reconnect` (`requeue`): leave and rejoin in a moment.
pub fn reconnect(
    bot: &Client,
    state: &State,
    inner: &mut Inner,
    who: Who,
    requeue: bool,
) -> Vec<String> {
    if !bot.logged_in() {
        // offline, maybe given up after auto_reconnect.max_attempts: an
        // owner starts it over
        if !who.owner {
            return err("the bot is offline: only an owner may rejoin it");
        }
        if !crate::resume_reconnect(bot) {
            return err("the bot isn't offline");
        }
        inner.autolog.pending = None;
        inner.backoff.reset();
        println!("connecting now (asked in game)");
        return say("rejoining now");
    }
    if inner.online_since.is_none() {
        return err("the bot isn't online");
    }
    if inner.autolog.pending.is_some() {
        return say("a disconnect is under way already");
    }
    inner.autolog.pending = Some(crate::autolog::Plan {
        message: "reconnect asked in game".to_owned(),
        wait: Some(std::time::Duration::from_secs(3)),
    });
    println!("reconnecting (asked in game)");
    let attached = attach_active(bot, state);
    tokio::spawn(crate::autolog::leave(
        bot.clone(),
        state.clone(),
        attached,
        inner.session_id,
    ));
    if requeue {
        say("rejoining in a moment (there is no queue skip: it goes to the back of the line)")
    } else {
        say("rejoining in a moment")
    }
}

/// Why `text` can't be said: too long (UTF-16 units, as vanilla checks),
/// or with what the server kicks for.
pub fn say_refusal(text: &str) -> Option<String> {
    if text.encode_utf16().count() > MAX_SAY {
        return Some(format!("at most {MAX_SAY} characters"));
    }
    text.chars()
        .any(|c| c.is_control() || c == '§')
        .then(|| "no control characters or §".to_owned())
}

/// `/pp say <text>`: a chat line from the bot, through the outbox (it
/// waits while someone is attached). The text is never logged.
pub fn chat(bot: &Client, state: &State, inner: &mut Inner, text: &str) -> Vec<String> {
    if let Some(why) = say_refusal(text) {
        return err(why);
    }
    if !bot.logged_in() {
        return err("the bot isn't online");
    }
    let attached = attach_active(bot, state);
    let tick = inner.tick;
    match inner.outbox.send(attached, tick, text.to_owned()) {
        Some(line) => {
            bot.chat(line);
            say("sent")
        }
        None if inner.outbox.new_dropped() => err("chat queue is full: message dropped"),
        None if attached => say("queued: it goes out when you detach"),
        None => say("queued"),
    }
}

/// `yaw` as a look direction: -180 up to 180.
pub fn wrap_yaw(yaw: f32) -> f32 {
    let y = yaw.rem_euclid(360.0);
    if y >= 180.0 { y - 360.0 } else { y }
}

/// The yaw and pitch to look at, given the current ones. `None` if the
/// pitch is outside -90 to 90.
pub fn rotation(now: (f32, f32), r: Rotation) -> Option<(f32, f32)> {
    let (yaw, pitch) = match r {
        Rotation::Both(y, p) => (y, p),
        Rotation::Yaw(y) => (y, now.1),
        Rotation::Pitch(p) => (now.0, p),
    };
    (-90.0..=90.0)
        .contains(&pitch)
        .then(|| (wrap_yaw(yaw), pitch))
}

pub fn rotate(bot: &Client, r: Rotation) -> Vec<String> {
    let Ok(look) = bot.direction() else {
        return err("the bot isn't in a world");
    };
    let Some((yaw, pitch)) = rotation((look.y_rot(), look.x_rot()), r) else {
        return err("the pitch is -90 (up) to 90 (down)");
    };
    match bot.set_direction(yaw, pitch) {
        Ok(()) => say(format!("looking at yaw {yaw:.1}, pitch {pitch:.1}")),
        Err(_) => err("the bot isn't in a world"),
    }
}

/// `/pp respawn`: respawn now if the bot is dead. Not for a task while a
/// person is attached: they respawn the bot themselves.
pub fn respawn(bot: &Client, state: &State, inner: &Inner, who: Who) -> Vec<String> {
    if !who.owner {
        let lim = &state.cfg().action_limiter;
        if lim.enabled && !lim.respawn {
            return err("action limiter: respawning is disabled");
        }
    }
    if !crate::life::is_dead(bot, inner) {
        return say("the bot isn't dead");
    }
    if who.uuid.is_none() && attach_active(bot, state) {
        return err("someone is attached: they respawn the bot");
    }
    bot.write_packet(ServerboundClientCommand {
        action: Action::PerformRespawn,
    });
    say("respawning")
}

/// `/pp kick [player]`: drop the pilot (there is one at most), or the
/// spectator it names.
pub fn kick(state: &State, who: Option<&str>) -> Vec<String> {
    let Some(handle) = &state.attach else {
        return err("attaching is off in the config");
    };
    let Some(pilot) = handle.attached() else {
        return match who.and_then(|w| crate::guest::kick_spectator(state, w)) {
            Some(name) => say(format!("{name} dropped")),
            None if who.is_some() => say(format!("{} isn't attached", who.unwrap_or(""))),
            None => say("nobody is attached"),
        };
    };
    if let Some(w) = who
        && !(pilot.name.eq_ignore_ascii_case(w) || w.parse::<Uuid>().is_ok_and(|u| u == pilot.uuid))
    {
        return match crate::guest::kick_spectator(state, w) {
            Some(name) => say(format!("{name} dropped")),
            None => say(format!("{w} isn't attached")),
        };
    }
    handle.detach();
    println!("pilot dropped (asked in game)");
    say(format!("{} dropped", pilot.name))
}

// tab list

/// Names per page of `tablist`, and per line.
const TAB_PAGE: usize = 36;
const TAB_LINE: usize = 6;

/// A page of names (1-based) as chat lines, and the number of pages.
pub fn tab_page(names: &[String], page: usize) -> (Vec<String>, usize) {
    let pages = names.len().div_ceil(TAB_PAGE).max(1);
    let from = (page.max(1) - 1).saturating_mul(TAB_PAGE).min(names.len());
    let slice = &names[from..(from + TAB_PAGE).min(names.len())];
    let lines = slice
        .chunks(TAB_LINE)
        .map(|c| {
            let mut line = String::from("§f");
            for (i, n) in c.iter().enumerate() {
                if i > 0 {
                    line.push_str("§7, §f");
                }
                line.push_str(n);
            }
            line
        })
        .collect();
    (lines, pages)
}

/// Everyone in the tab list, sorted without regard to case. Read in place:
/// the list is big and holds skins.
pub fn tab_names(bot: &Client) -> Vec<String> {
    let mut names: Vec<String> = bot
        .component::<azalea::local_player::TabList>()
        .map(|t| t.values().map(|p| p.profile.name.clone()).collect())
        .unwrap_or_default();
    names.sort_unstable_by(|a, b| {
        a.bytes()
            .map(|x| x.to_ascii_lowercase())
            .cmp(b.bytes().map(|x| x.to_ascii_lowercase()))
    });
    names
}

pub fn tablist(bot: &Client, page: usize) -> Vec<String> {
    let names = tab_names(bot);
    if names.is_empty() {
        return say("the tab list is empty");
    }
    let pages = names.len().div_ceil(TAB_PAGE).max(1);
    if page > pages {
        return err(format!("{} players online, {pages} pages", names.len()));
    }
    let (page_lines, pages) = tab_page(&names, page);
    let mut lines = vec![format!(
        "§b[pp] §f{} online §7(page {page}/{pages}{})",
        names.len(),
        if page < pages {
            ": /pp tablist <page>"
        } else {
            ""
        }
    )];
    lines.extend(page_lines);
    lines
}

/// The online players as UUID and name, the bot left out (for `stalk`),
/// read in place: no skins are copied.
pub fn tab_players(bot: &Client) -> HashMap<Uuid, String> {
    let me = bot.uuid();
    bot.component::<azalea::local_player::TabList>()
        .map(|t| {
            t.values()
                .filter(|p| p.profile.uuid != me)
                .map(|p| (p.profile.uuid, p.profile.name.clone()))
                .collect()
        })
        .unwrap_or_default()
}

// inventory

/// The slots `inv` numbers: 1 to 9 the hotbar, 10 to 36 the inventory, 37
/// to 40 the armour (head to feet), 41 the offhand.
pub const SLOTS: usize = 41;

/// The inventory menu slot of `n` (1 to [`SLOTS`]).
pub fn menu_slot(n: usize) -> Option<usize> {
    match n {
        1..=9 => Some(35 + n),
        10..=36 => Some(n - 1),
        37..=40 => Some(n - 32),
        41 => Some(45),
        _ => None,
    }
}

/// The swap click that trades slots `a` and `b`: one of them must be a
/// hotbar slot or the offhand. The source slot and the target (0 to 8 the
/// hotbar, 40 the offhand).
pub fn plan_swap(a: usize, b: usize) -> Result<(u16, u8), &'static str> {
    let target = |n: usize| match n {
        1..=9 => Some((n - 1) as u8),
        41 => Some(40),
        _ => None,
    };
    let (source, target) = match (target(a), target(b)) {
        (_, Some(t)) => (a, t),
        (Some(t), None) => (b, t),
        (None, None) => return Err("one of the slots must be 1-9 (the hotbar) or 41 (offhand)"),
    };
    let slot = menu_slot(source).ok_or("no such slot")?;
    Ok((slot as u16, target))
}

fn item_line(n: usize, item: &ItemStack) -> Option<String> {
    let data = item.as_present()?;
    Some(format!("§7{n}§f {} x{}", data.kind, data.count))
}

/// Why the inventory can't be used now, if so: a container is open, the
/// bot's hands are taken (an eat, a totem swap, armor on), it is moving or
/// busy with a pull or a walk. Nothing but one thing at a time touches it.
fn inventory_blocked(bot: &Client, state: &State, inner: &Inner) -> Option<&'static str> {
    if state.hands.taken() || inner.totem.swapping() || inner.tick < inner.armor_next {
        return Some("the bot's hands are busy: try again in a moment");
    }
    if inner.busy || !crate::act::stationary(bot) {
        return Some("the bot is busy: try again in a moment");
    }
    let closed = bot.component::<Inventory>().is_ok_and(|i| i.id == 0);
    (!closed).then_some("a container is open")
}

fn inv_limited(state: &State, who: Who) -> bool {
    !who.owner && state.cfg().action_limiter.enabled && !state.cfg().action_limiter.inventory
}

pub fn inventory(bot: &Client, state: &State, inner: &Inner, who: Who, op: Inv) -> Vec<String> {
    match op {
        Inv::Show => {
            let held = bot.selected_hotbar_slot().map_or(0, |s| usize::from(s) + 1);
            let items: Vec<String> = crate::supplies::with_inventory(bot, |m| {
                (1..=SLOTS)
                    .filter_map(|n| item_line(n, m.slot(menu_slot(n)?)?))
                    .collect()
            });
            if items.is_empty() {
                return say("the inventory is empty");
            }
            let mut lines = vec![format!("§b[pp] §fitems §7(holding slot {held})")];
            for chunk in items.chunks(4) {
                lines.push(chunk.join("§7 · "));
            }
            lines
        }
        Inv::Hold(n) => {
            if !(1..=9).contains(&n) {
                return err("slot must be 1 to 9");
            }
            if inv_limited(state, who) {
                return err("action limiter: inventory is disabled");
            }
            if let Some(why) = inventory_blocked(bot, state, inner) {
                return err(why);
            }
            bot.set_selected_hotbar_slot((n - 1) as u8);
            say(format!("holding slot {n}"))
        }
        Inv::Drop(n) => {
            if let Some(why) = inventory_blocked(bot, state, inner) {
                return err(why);
            }
            let Some(slot) = menu_slot(n) else {
                return err("no such slot");
            };
            let Ok(Some(menu)) = bot.open_inventory() else {
                return err("can't open the inventory now");
            };
            menu.click(ThrowClick::All { slot: slot as u16 });
            say(format!("dropped slot {n}"))
        }
        Inv::Swap(a, b) => {
            if inv_limited(state, who) {
                return err("action limiter: inventory is disabled");
            }
            if let Some(why) = inventory_blocked(bot, state, inner) {
                return err(why);
            }
            let (source_slot, target_slot) = match plan_swap(a, b) {
                Ok(p) => p,
                Err(e) => return err(e),
            };
            let Ok(Some(menu)) = bot.open_inventory() else {
                return err("can't open the inventory now");
            };
            menu.click(SwapClick {
                source_slot,
                target_slot,
            });
            say(format!("swapped slots {a} and {b}"))
        }
    }
}

// watch lists

fn names_text(list: &[String]) -> String {
    if list.is_empty() {
        "nobody".to_owned()
    } else {
        list.join(", ")
    }
}

/// `/pp ignore|stalk [list|add <name>|rm <name>]` on the top-level list
/// `key` (`ignore` or `stalk`).
pub fn names(state: &State, inner: &mut crate::Guard<'_>, key: &'static str, args: &[String]) -> Vec<String> {
    let cfg = state.cfg();
    let list = if key == "ignore" {
        &cfg.ignore
    } else {
        &cfg.stalk
    };
    let verb = args.first().map(|a| a.to_lowercase());
    match (verb.as_deref(), args.get(1)) {
        (None | Some("list"), None) => say(format!("{key}: {}", names_text(list))),
        (Some(v), Some(who)) if args.len() == 2 && edit_verb(v).is_some() => {
            edit_names(state, inner, key, edit_verb(v).unwrap_or(false), who)
        }
        _ => err(format!("use /pp {key} [list|add <name>|rm <name>]")),
    }
}

/// Add to or take from the top-level `key` list. A removal takes the name
/// off `visual_range.ignore` too (the same list, as it was).
pub fn edit_names(
    state: &State,
    inner: &mut crate::Guard<'_>,
    key: &'static str,
    add: bool,
    who: &str,
) -> Vec<String> {
    let cfg = state.cfg();
    let list = if key == "ignore" {
        &cfg.ignore
    } else {
        &cfg.stalk
    };
    let mut changed = false;
    match watch::edit_names(list, add, who) {
        Ok(Some(next)) => {
            if let Err(e) = settings::set_value(state, inner, key, next.into()) {
                return err(e);
            }
            changed = true;
        }
        Ok(None) => {}
        Err(e) => return err(e),
    }
    if key == "ignore"
        && !add
        && let Ok(Some(next)) = watch::edit_names(&cfg.visual_range.ignore, false, who)
    {
        if let Err(e) = settings::set_value(state, inner, "visual_range.ignore", next.into()) {
            return err(e);
        }
        changed = true;
    }
    say(format!(
        "{who} {}",
        match (changed, add) {
            (true, true) => format!("added to {key}"),
            (true, false) => format!("taken off {key}"),
            (false, true) => format!("is already on {key}"),
            (false, false) => format!("isn't on {key}"),
        }
    ))
}

/// `/pp queuewarning [list|add <position>|rm <position>]`.
pub fn queue_warning(state: &State, inner: &mut crate::Guard<'_>, args: &[String]) -> Vec<String> {
    let verb = args.first().map(|a| a.to_lowercase());
    match (verb.as_deref(), args.get(1)) {
        (None | Some("list"), None) => {
            let list = &state.cfg().queue_warning;
            say(format!(
                "queue warnings at: {}",
                if list.is_empty() {
                    "none".to_owned()
                } else {
                    list.iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ))
        }
        (Some(v), Some(pos)) if args.len() == 2 && edit_verb(v).is_some() => {
            let Ok(pos) = pos.parse::<u32>() else {
                return err("a queue position is a number");
            };
            let add = edit_verb(v).unwrap_or(false);
            let list = state.cfg().queue_warning.clone();
            match watch::edit_positions(&list, add, pos) {
                Ok(Some(next)) => {
                    match settings::set_value(state, inner, "queue_warning", json!(next)) {
                        Ok(()) => say(format!(
                            "position {pos} {}",
                            if add { "added" } else { "removed" }
                        )),
                        Err(e) => err(e),
                    }
                }
                Ok(None) => say(format!(
                    "position {pos} {}",
                    if add {
                        "is already there"
                    } else {
                        "isn't there"
                    }
                )),
                Err(e) => err(e),
            }
        }
        _ => err("use /pp queuewarning [list|add <position>|rm <position>]"),
    }
}

/// `/pp sessionlimit [<minutes>|off|warn add|rm <minutes>]`.
pub fn session_limit(state: &State, inner: &mut crate::Guard<'_>, args: &[String]) -> Vec<String> {
    let cfg = state.cfg();
    let limit = &cfg.session_limit;
    let words: Vec<String> = args.iter().map(|a| a.to_lowercase()).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let set = |inner: &mut crate::Guard<'_>, path: &str, value: Value| {
        settings::set_value(state, inner, path, value)
    };
    match words.as_slice() {
        [] => {
            let warns = limit
                .warnings_min
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            if limit.minutes == 0 {
                say(format!(
                    "session limit off (warnings at {warns} min before)"
                ))
            } else {
                say(format!(
                    "session limit {} min, warnings at {warns} min before",
                    limit.minutes
                ))
            }
        }
        ["off" | "none"] => match set(inner, "session_limit.minutes", json!(0)) {
            Ok(()) => say("session limit off"),
            Err(e) => err(e),
        },
        [n] => {
            let Ok(minutes) = n.parse::<u32>() else {
                return err("use /pp sessionlimit [<minutes>|off|warn add|rm <minutes>]");
            };
            match set(inner, "session_limit.minutes", json!(minutes)) {
                Ok(()) => say(format!("session limit {minutes} min")),
                Err(e) => err(e),
            }
        }
        ["warn" | "warnings", v, n] if edit_verb(v).is_some() => {
            let Ok(m) = n.parse::<u32>() else {
                return err("minutes before the end, a number");
            };
            let mut next = limit.warnings_min.clone();
            let add = edit_verb(v).unwrap_or(false);
            let at = next.iter().position(|w| *w == m);
            match (add, at) {
                (true, Some(_)) | (false, None) => {
                    return say(format!(
                        "{m} min {}",
                        if add {
                            "is already there"
                        } else {
                            "isn't there"
                        }
                    ));
                }
                (true, None) => {
                    next.push(m);
                    next.sort_unstable_by(|a, b| b.cmp(a));
                }
                (false, Some(i)) => {
                    next.remove(i);
                }
            }
            match set(inner, "session_limit.warnings_min", json!(next)) {
                Ok(()) => say(format!(
                    "warning {m} min {}",
                    if add { "added" } else { "removed" }
                )),
                Err(e) => err(e),
            }
        }
        _ => err("use /pp sessionlimit [<minutes>|off|warn add|rm <minutes>]"),
    }
}

// tasks

/// The task `tasks add ...` makes from its words (the command keeps its
/// case). `now` is Unix seconds.
pub fn parse_task(args: &[String], now: u64, created_by: Option<Uuid>) -> Result<Task, String> {
    const USAGE: &str = "use /pp tasks add timed <delay> <cmd> | interval <every> <cmd> | event connect|disconnect|death <cmd>";
    let words: Vec<String> = args.iter().map(|a| a.to_lowercase()).collect();
    let rest = |from: usize| args.get(from..).unwrap_or_default().join(" ");
    let when_and_command = match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["timed" | "after" | "in", delay, _, ..] => {
            let secs = watch::parse_duration(delay)
                .filter(|s| (1..=watch::MAX_DELAY_S).contains(s))
                .ok_or("the delay is 1s to 7d: 90, 90s, 10m, 2h, 1d")?;
            (When::Timed { at: now.saturating_add(secs) }, rest(2))
        }
        ["interval" | "every", every, _, ..] => {
            let secs = watch::parse_duration(every)
                .filter(|s| (watch::MIN_INTERVAL_S..=watch::MAX_DELAY_S).contains(s))
                .ok_or("the interval is 10s to 7d: 90, 90s, 10m, 2h, 1d")?;
            (When::Interval { every_s: secs }, rest(2))
        }
        ["event" | "on", event, _, ..] => {
            let event =
                TaskEvent::parse(event).ok_or("the event is connect, disconnect or death")?;
            (When::Event { event }, rest(2))
        }
        _ => return Err(USAGE.to_owned()),
    };
    let (when, command) = when_and_command;
    let task = Task {
        when,
        command,
        created_by,
    };
    task.check()?;
    Ok(task)
}

/// `/pp tasks ...`: owners only.
pub fn tasks(state: &State, inner: &mut crate::Guard<'_>, who: Who, args: &[String]) -> Vec<String> {
    if !who.owner {
        return owners_only();
    }
    let now = crate::unix_now();
    let verb = args.first().map(|a| a.to_lowercase());
    match verb.as_deref() {
        None | Some("list") if args.len() <= 1 => {
            let list = &state.cfg().tasks;
            if list.is_empty() {
                return say("no tasks: /pp tasks add ...");
            }
            let mut lines = vec![format!("§b[pp] §ftasks §7({})", list.len())];
            for (i, t) in list.iter().enumerate() {
                lines.push(format!("§f{}. §7{}", i + 1, t.describe(now)));
            }
            lines
        }
        Some("add") => {
            let list = state.cfg().tasks.clone();
            let task = match parse_task(&args[1..], now, who.uuid) {
                Ok(t) => t,
                Err(e) => return err(e),
            };
            let next = match watch::add_task(&list, task) {
                Ok(n) => n,
                Err(e) => return err(e),
            };
            save_tasks(state, inner, &next, "task added")
        }
        Some("rm" | "remove" | "del") if args.len() == 2 => {
            let list = state.cfg().tasks.clone();
            let Some(i) = args
                .get(1)
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| (1..=list.len()).contains(n))
            else {
                return err("give the task's number (/pp tasks list)");
            };
            let mut next = list;
            next.remove(i - 1);
            save_tasks(state, inner, &next, "task removed")
        }
        _ => err("use /pp tasks [list|add ...|rm <n>] (help tasks)"),
    }
}

fn save_tasks(state: &State, inner: &mut crate::Guard<'_>, next: &[Task], done: &str) -> Vec<String> {
    match settings::set_raw(
        state,
        inner,
        settings::TASKS,
        serde_json::to_value(next).unwrap_or_default(),
    ) {
        Ok(()) => say(done),
        Err(e) => err(e),
    }
}

/// Whether a task runs as an owner now: its creator still is one (a task
/// without one is the operator's, from config.json).
pub fn task_owner(task: &Task, station: &Station, cfg: &Config, allow: &HashSet<Uuid>) -> bool {
    task.created_by
        .is_none_or(|u| crate::owner::is_owner(station, cfg, allow, u))
}

/// Run a task's command as an owner; what it answers goes to the log's
/// first word only (the command text is never logged).
pub fn run_task(bot: &Client, state: &State, inner: &mut crate::Guard<'_>, task: &Task) {
    let word = task.command.split_whitespace().next().unwrap_or("");
    if !task_owner(task, &inner.station, &state.cfg(), &inner.attach_allow) {
        println!("task skipped: its creator is no longer an owner ({word})");
        return;
    }
    if let Err(e) = task.check() {
        println!("task skipped: {e} ({word})");
        return;
    }
    let who = Who {
        uuid: None,
        owner: true,
        spectator: false,
    };
    let lines = crate::pilot::run(bot, state, inner, &task.command, who);
    println!("task ran: {word}");
    if let Some(line) = lines.first() {
        crate::notify_pilot(state, &format!("§7[task {word}] {line}"));
    }
}

/// Run the tasks set for `event`.
pub fn run_event(bot: &Client, state: &State, inner: &mut crate::Guard<'_>, event: TaskEvent) {
    for task in watch::on_event(&state.cfg().tasks, event) {
        run_task(bot, state, inner, &task);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    fn hook(url: &str) -> WebhookConfig {
        WebhookConfig {
            url: url.to_owned(),
            format: Format::Json,
            events: vec![],
            coords: false,
            mention: String::new(),
        }
    }

    const URL: &str = "https://discord.com/api/webhooks/123/secrettoken";

    #[test]
    fn webhook_commands_parse() {
        assert_eq!(parse_webhook(&args(&[])).unwrap(), HookCmd::List);
        assert_eq!(parse_webhook(&args(&["list"])).unwrap(), HookCmd::List);
        assert_eq!(parse_webhook(&args(&["reset"])).unwrap(), HookCmd::Reset);
        assert_eq!(parse_webhook(&args(&["rm", "2"])).unwrap(), HookCmd::Rm(1));
        assert_eq!(
            parse_webhook(&args(&["test", "1"])).unwrap(),
            HookCmd::Test(0)
        );
        let HookCmd::Add(AddHook(h)) = parse_webhook(&args(&[
            "add",
            URL,
            "format",
            "discord",
            "events",
            "pull_done,Death",
            "coords",
            "on",
        ]))
        .unwrap() else {
            panic!("add");
        };
        assert_eq!(h.url, URL, "the URL keeps its case");
        assert_eq!(h.format, Format::Discord);
        assert_eq!(h.events, [Kind::PullDone, Kind::Death]);
        assert!(h.coords);
        let HookCmd::Add(AddHook(h)) = parse_webhook(&args(&["add", URL])).unwrap() else {
            panic!("add");
        };
        assert!(h.events.is_empty() && !h.coords && h.format == Format::Json);
        assert_eq!(
            parse_webhook(&args(&["1", "events", "all"])).unwrap(),
            HookCmd::Set(0, HookField::Events(vec![]))
        );
        assert_eq!(
            parse_webhook(&args(&["2", "coords", "off"])).unwrap(),
            HookCmd::Set(1, HookField::Coords(false))
        );
        assert_eq!(
            parse_webhook(&args(&["1", "mention", "off"])).unwrap(),
            HookCmd::Set(0, HookField::Mention(String::new()))
        );
        assert_eq!(
            parse_webhook(&args(&["1", "format", "json"])).unwrap(),
            HookCmd::Set(0, HookField::Format(Format::Json))
        );
        assert_eq!(
            parse_webhook(&args(&["1", "events", "stalk,queue_warning,session-limit"])).unwrap(),
            HookCmd::Set(
                0,
                HookField::Events(vec![Kind::Stalk, Kind::QueueWarning, Kind::SessionLimit])
            )
        );
        for bad in [
            vec!["add"],
            vec!["add", "http://example.com/x"],
            vec!["add", "ftp://x.test/"],
            vec!["add", "not a url"],
            vec!["add", URL, "format", "xml"],
            vec!["add", URL, "events", "nonsense"],
            vec!["add", URL, "coords", "maybe"],
            vec!["add", URL, "format"],
            vec!["rm", "0"],
            vec!["rm", "x"],
            vec!["test"],
            vec!["1", "events"],
            vec!["1", "nothing", "x"],
            vec!["1", "format", "xml"],
        ] {
            let e = parse_webhook(&args(&bad))
                .err()
                .unwrap_or_else(|| panic!("{bad:?}"));
            assert!(!e.contains("secrettoken"), "{e}");
        }
        // https only, but http to localhost works
        assert!(parse_webhook(&args(&["add", "http://localhost:8096/hook"])).is_ok());
        assert!(parse_webhook(&args(&["add", "http://127.0.0.1/hook"])).is_ok());
        assert!(parse_webhook(&args(&["add", "http://10.0.0.2/hook"])).is_err());
    }

    #[test]
    fn webhooks_are_added_changed_and_removed() {
        let list = vec![hook("https://a.test/")];
        let add = |url: &str| {
            let HookCmd::Add(a) = parse_webhook(&args(&["add", url])).unwrap() else {
                panic!("add");
            };
            HookCmd::Add(a)
        };
        let next = apply_webhook(&list, add("https://b.test/")).unwrap();
        assert_eq!(next.len(), 2);
        assert!(
            apply_webhook(&next, add("https://b.test/")).is_err(),
            "twice"
        );
        let full: Vec<WebhookConfig> = (0..MAX_WEBHOOKS)
            .map(|i| hook(&format!("https://h{i}.test/")))
            .collect();
        assert!(apply_webhook(&full, add("https://more.test/")).is_err());
        let next = apply_webhook(&next, HookCmd::Set(1, HookField::Coords(true))).unwrap();
        assert!(next[1].coords && !next[0].coords);
        let next =
            apply_webhook(&next, HookCmd::Set(0, HookField::Format(Format::Discord))).unwrap();
        assert_eq!(next[0].format, Format::Discord);
        let next = apply_webhook(
            &next,
            HookCmd::Set(0, HookField::Mention("123456789012345678".into())),
        )
        .unwrap();
        assert_eq!(next[0].mention, "123456789012345678");
        assert!(
            apply_webhook(
                &next,
                HookCmd::Set(0, HookField::Mention("@everyone".into()))
            )
            .is_err()
        );
        assert!(apply_webhook(&next, HookCmd::Set(5, HookField::Coords(true))).is_err());
        let next = apply_webhook(&next, HookCmd::Rm(0)).unwrap();
        assert_eq!(next.len(), 1);
        assert!(apply_webhook(&next, HookCmd::Rm(3)).is_err());
    }

    #[test]
    fn the_webhook_list_never_shows_a_url() {
        let mut h = hook(URL);
        h.format = Format::Discord;
        h.events = vec![Kind::PullDone];
        h.mention = "123456789012345678".to_owned();
        let text = webhook_lines(&[h, hook("https://other.test/hook?token=abc")]).join("\n");
        for secret in [
            "discord.com",
            "secrettoken",
            "other.test",
            "token=abc",
            "https://",
        ] {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(
            text.contains("url set")
                && text.contains("pull_done")
                && text.contains("123456789012345678")
        );
        assert!(text.contains("1.") && text.contains("2."));
        assert!(webhook_lines(&[]).join("").contains("no webhooks"));
        // a Debug of an add never holds the URL either
        let HookCmd::Add(a) = parse_webhook(&args(&["add", URL])).unwrap() else {
            panic!("add");
        };
        assert!(!format!("{:?}", HookCmd::Add(a)).contains("secrettoken"));
    }

    #[test]
    fn every_event_kind_has_a_name() {
        // exhaustive: a new kind fails to build here until it is listed
        fn index(k: Kind) -> usize {
            match k {
                Kind::Connected => 0,
                Kind::Disconnected => 1,
                Kind::PullQueued => 2,
                Kind::PullDone => 3,
                Kind::PullFailed => 4,
                Kind::ChamberAdded => 5,
                Kind::ChamberForgotten => 6,
                Kind::Attached => 7,
                Kind::Detached => 8,
                Kind::Spectator => 9,
                Kind::PlayerEntered => 10,
                Kind::PlayerLeft => 11,
                Kind::AutoDisconnect => 12,
                Kind::Death => 13,
                Kind::TotemPop => 14,
                Kind::NoTotems => 15,
                Kind::NoFood => 16,
                Kind::Stalk => 17,
                Kind::QueueWarning => 18,
                Kind::SessionLimit => 19,
                Kind::Test => 20,
            }
        }
        let mut seen: Vec<usize> = Kind::ALL.iter().map(|k| index(*k)).collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..Kind::ALL.len()).collect::<Vec<_>>());
        for k in Kind::ALL {
            assert_eq!(Kind::parse(&k.name()), Some(k));
        }
        assert_eq!(Kind::parse("Pull-Done"), Some(Kind::PullDone));
        assert_eq!(Kind::parse("nope"), None);
    }

    #[test]
    fn api_users_are_set_and_removed_under_any_spelling() {
        let u = Uuid::from_u128(5);
        let other = Uuid::from_u128(6);
        let current = json!({u.simple().to_string(): "old", other.to_string(): "keep"});
        let next = users_after(&current, u, Some("a new long password"));
        assert_eq!(next[u.to_string()], "a new long password");
        assert_eq!(next[other.to_string()], "keep");
        assert_eq!(next.as_object().unwrap().len(), 2, "the old spelling went");
        let gone = users_after(&next, u, None);
        assert_eq!(gone.as_object().unwrap().len(), 1);
        assert_eq!(
            users_after(&Value::Null, u, Some("x"))
                .as_object()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn rotation_wraps_the_yaw_and_limits_the_pitch() {
        assert_eq!(
            rotation((10.0, 20.0), Rotation::Both(90.0, 45.0)),
            Some((90.0, 45.0))
        );
        assert_eq!(
            rotation((10.0, 20.0), Rotation::Yaw(190.0)),
            Some((-170.0, 20.0))
        );
        assert_eq!(
            rotation((10.0, 20.0), Rotation::Yaw(-190.0)),
            Some((170.0, 20.0))
        );
        assert_eq!(
            rotation((10.0, 20.0), Rotation::Pitch(-90.0)),
            Some((10.0, -90.0))
        );
        assert_eq!(rotation((10.0, 20.0), Rotation::Pitch(91.0)), None);
        assert_eq!(rotation((10.0, 20.0), Rotation::Both(0.0, -91.0)), None);
        assert_eq!(wrap_yaw(180.0), -180.0);
        assert_eq!(wrap_yaw(360.0), 0.0);
    }

    #[test]
    fn the_tab_list_is_paged() {
        let names: Vec<String> = (0..80).map(|i| format!("p{i:02}")).collect();
        let (lines, pages) = tab_page(&names, 1);
        assert_eq!(pages, 3);
        assert_eq!(lines.len(), TAB_PAGE / TAB_LINE);
        assert!(lines[0].contains("p00") && !lines.join("").contains("p36"));
        let (lines, _) = tab_page(&names, 3);
        assert!(lines.join("").contains("p79") && !lines.join("").contains("p71"));
        assert_eq!(tab_page(&names, 4).0.len(), 0, "past the end");
        assert_eq!(tab_page(&[], 1), (vec![], 1));
        assert_eq!(tab_page(&names[..1], 1).1, 1);
    }

    #[test]
    fn inventory_slots_map_to_menu_slots() {
        // hotbar 1-9 are menu 36-44, the inventory 10-36 menu 9-35
        assert_eq!(menu_slot(1), Some(36));
        assert_eq!(menu_slot(9), Some(44));
        assert_eq!(menu_slot(10), Some(9));
        assert_eq!(menu_slot(36), Some(35));
        assert_eq!(menu_slot(37), Some(5), "the helmet");
        assert_eq!(menu_slot(40), Some(8), "the boots");
        assert_eq!(menu_slot(41), Some(45), "the offhand");
        assert_eq!(menu_slot(0), None);
        assert_eq!(menu_slot(42), None);
        let all: std::collections::HashSet<usize> = (1..=SLOTS).filter_map(menu_slot).collect();
        assert_eq!(all.len(), SLOTS, "no two share a slot");
    }

    #[test]
    fn a_swap_needs_a_hotbar_slot_or_the_offhand() {
        assert_eq!(plan_swap(10, 1), Ok((9, 0)));
        assert_eq!(plan_swap(1, 10), Ok((9, 0)));
        assert_eq!(plan_swap(20, 9), Ok((19, 8)));
        assert_eq!(plan_swap(12, 41), Ok((11, 40)));
        assert_eq!(plan_swap(41, 12), Ok((11, 40)));
        assert_eq!(plan_swap(37, 3), Ok((5, 2)), "armour with the hotbar");
        assert!(plan_swap(10, 11).is_err());
        assert!(plan_swap(37, 38).is_err());
    }

    #[test]
    fn tasks_are_made_from_words() {
        let now = 1_000;
        let t = parse_task(&args(&["timed", "10m", "autoeat", "on"]), now, None).unwrap();
        assert_eq!(
            t,
            Task {
                when: When::Timed { at: now + 600 },
                command: "autoeat on".into(),
                created_by: None,
            }
        );
        let t = parse_task(
            &args(&["interval", "1h", "Say", "Hello", "There"]),
            now,
            None,
        )
        .unwrap();
        assert_eq!(t.when, When::Interval { every_s: 3600 });
        assert_eq!(t.command, "Say Hello There", "the command keeps its case");
        let t = parse_task(&args(&["event", "death", "status"]), now, None).unwrap();
        assert_eq!(
            t.when,
            When::Event {
                event: TaskEvent::Death
            }
        );
        for bad in [
            vec![],
            vec!["timed"],
            vec!["timed", "10m"],
            vec!["timed", "0", "afk", "on"],
            vec!["timed", "8d", "afk", "on"],
            vec!["interval", "5s", "afk", "on"],
            vec!["interval", "soon", "afk", "on"],
            vec!["event", "sunrise", "status"],
            vec!["event", "connect", "restart"],
            vec!["event", "connect", "reconnect"],
            vec!["interval", "1m", "tasks", "list"],
            vec!["interval", "1m", "nonsense"],
            vec!["whenever", "1m", "afk", "on"],
        ] {
            assert!(parse_task(&args(&bad), now, None).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn restarting_exits_with_a_code_that_restarts_under_either_policy() {
        // Restart=always restarts on any exit; on-failure only on a non-zero one
        assert_ne!(RESTART_EXIT, 0);
        assert!((1..=255).contains(&RESTART_EXIT));
    }

    use crate::settings::tests::state_in;

    fn lookup(known: &'static [(&'static str, u128)]) -> impl Fn(&Inner, &str) -> Option<Uuid> {
        move |_, w| {
            known
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(w))
                .map(|(_, u)| Uuid::from_u128(*u))
                .or_else(|| w.parse().ok())
        }
    }

    const KNOWN: &[(&str, u128)] = &[("Steve", 1), ("Alex", 2), ("Bob", 3)];

    fn names(u: Uuid) -> Option<String> {
        KNOWN
            .iter()
            .find(|(_, n)| Uuid::from_u128(*n) == u)
            .map(|(n, _)| (*n).to_owned())
    }

    fn owner_state(name: &str) -> (State, crate::Guard<'static>, String) {
        let file = json!({"attach": {"bind": "127.0.0.1:25570",
            "allow": [Uuid::from_u128(1), Uuid::from_u128(2)]}});
        let (state, mut inner, dir) = state_in(name, file);
        inner.attach_allow = state
            .cfg()
            .attach
            .as_ref()
            .unwrap()
            .allow
            .iter()
            .copied()
            .collect();
        (state, inner, dir)
    }

    fn said(lines: Vec<String>) -> String {
        lines.join("\n")
    }

    #[test]
    fn owners_are_added_and_the_last_one_stays() {
        let (state, mut inner, dir) = owner_state("owners");
        let (steve, alex) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let pilot = Who {
            uuid: Some(alex),
            owner: false,
            spectator: false,
        };
        let owner = Who {
            uuid: Some(steve),
            owner: true,
            spectator: false,
        };
        let run = |inner: &mut crate::Guard<'_>, who, a: &[&str]| {
            said(owner_with(
                &state,
                inner,
                who,
                &args(a),
                &lookup(KNOWN),
                &names,
            ))
        };
        // the first allowed entry owns the bot, by default
        assert!(run(&mut inner, pilot, &[]).contains("Steve"));
        // a pilot may look, never change
        let e = run(&mut inner, pilot, &["add", "Alex"]);
        assert!(e.contains("only an owner"), "{e}");
        assert!(run(&mut inner, pilot, &["rm", "Steve"]).contains("only an owner"));
        assert_eq!(inner.station.owners, None, "nothing was written");
        // an owner adds (the stored list starts from the default one)
        let r = run(&mut inner, owner, &["add", "alex"]);
        assert!(r.contains("is now an owner"), "{r}");
        assert_eq!(inner.station.owners, Some(vec![steve, alex]));
        assert!(run(&mut inner, owner, &["add", "Alex"]).contains("is already"));
        // someone who can't attach yet is told so
        let r = run(&mut inner, owner, &["add", "Bob"]);
        assert!(r.contains("whitelist"), "{r}");
        assert!(run(&mut inner, owner, &["add", "nobody"]).contains("isn't online"));
        // and it is on disk
        let back = crate::station::Station::load(&state.cfg().chambers_file).unwrap();
        assert_eq!(back.owners, Some(vec![steve, alex, Uuid::from_u128(3)]));
        // removing down to the last
        run(&mut inner, owner, &["rm", "Bob"]);
        assert!(run(&mut inner, owner, &["rm", "Steve"]).contains("is no longer an owner"));
        assert_eq!(inner.station.owners, Some(vec![alex]));
        let last = Who {
            uuid: Some(alex),
            owner: true,
            spectator: false,
        };
        let r = run(&mut inner, last, &["rm", "Alex"]);
        assert!(r.contains("last owner"), "{r}");
        assert_eq!(inner.station.owners, Some(vec![alex]), "kept");
        assert!(run(&mut inner, last, &["rm", "Bob"]).contains("isn't an owner"));
        assert!(run(&mut inner, last, &["frob"]).contains("use /pp owner"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn webhooks_change_live_and_their_urls_are_never_said() {
        let (state, mut inner, dir) = state_in(
            "webhooks",
            json!({
                "webhooks": [{"url": "https://file.test/hook?token=filesecret", "events": ["pull_done"]}]
            }),
        );
        let run = |inner: &mut crate::Guard<'_>, a: &[&str]| said(webhook("Bot", &state, inner, &args(a)));
        let all = |out: &str| {
            for secret in ["filesecret", "file.test", "urlsecret", "other.test"] {
                assert!(!out.contains(secret), "{out}");
            }
        };
        let out = run(&mut inner, &["list"]);
        all(&out);
        assert!(
            out.contains("1.") && out.contains("pull_done") && out.contains("url set"),
            "{out}"
        );
        // an add: live at once, kept in station.json, config.json's list is replaced
        let out = run(
            &mut inner,
            &[
                "add",
                "https://other.test/x/urlsecret",
                "format",
                "discord",
                "events",
                "stalk,death",
                "coords",
                "on",
            ],
        );
        all(&out);
        assert!(out.contains("2."), "{out}");
        let live = state.cfg().webhooks.clone();
        assert_eq!(live.len(), 2);
        assert_eq!(live[1].events, [Kind::Stalk, Kind::Death]);
        assert!(live[1].coords && live[1].format == Format::Discord);
        let saved =
            std::fs::read_to_string(crate::station::file(&state.cfg().chambers_file)).unwrap();
        assert!(saved.contains("urlsecret"), "kept for the next start");
        // fields
        all(&run(&mut inner, &["2", "events", "all"]));
        all(&run(&mut inner, &["2", "coords", "off"]));
        all(&run(&mut inner, &["2", "mention", "123456789012345678"]));
        all(&run(&mut inner, &["2", "format", "json"]));
        let hook = state.cfg().webhooks[1].clone();
        assert!(hook.events.is_empty() && !hook.coords);
        assert_eq!(hook.mention, "123456789012345678");
        assert_eq!(hook.format, Format::Json);
        // bad input changes nothing and holds no URL
        for bad in [
            vec!["add", "http://evil.test/urlsecret"],
            vec!["add", "https://other.test/x/urlsecret"],
            vec!["3", "events", "nonsense"],
            vec!["9", "coords", "on"],
            vec!["rm", "9"],
            vec!["test", "9"],
            vec!["2", "mention", "@everyone"],
        ] {
            let out = run(&mut inner, &bad);
            all(&out);
            assert!(out.contains("§c"), "{bad:?}: {out}");
        }
        assert_eq!(state.cfg().webhooks.len(), 2);
        // a test goes to one webhook
        assert!(run(&mut inner, &["test", "2"]).contains("test event sent"));
        // remove, then back to config.json's
        all(&run(&mut inner, &["rm", "1"]));
        assert_eq!(state.cfg().webhooks.len(), 1);
        assert!(run(&mut inner, &["reset"]).contains("config.json's again"));
        let cfg = state.cfg();
        assert_eq!(cfg.webhooks.len(), 1);
        assert_eq!(cfg.webhooks[0].events, [Kind::PullDone]);
        assert!(run(&mut inner, &["reset"]).contains("aren't changed"));
        // the list is empty after removing the last
        run(&mut inner, &["rm", "1"]);
        assert!(run(&mut inner, &[]).contains("no webhooks"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn api_users_never_say_their_password() {
        let (state, mut inner, dir) = state_in(
            "apiusers",
            json!({
                "api": {"enabled": true, "bind": "127.0.0.1:8095", "admin_password": "hunter2hunter2"},
            }),
        );
        let run = |inner: &mut crate::Guard<'_>, a: &[&str]| {
            said(apiuser_with(&state, inner, &args(a), &lookup(KNOWN)))
        };
        let pw = "UserPassword-12345";
        let out = run(&mut inner, &["add", "Steve", pw]);
        assert!(!out.contains(pw), "{out}");
        assert!(
            out.contains("Steve") && out.contains("after a restart"),
            "{out}"
        );
        // for the next start; the running API is as it was
        assert!(state.cfg().api.users.is_empty());
        let saved =
            std::fs::read_to_string(crate::station::file(&state.cfg().chambers_file)).unwrap();
        assert!(saved.contains(pw) && saved.contains(&Uuid::from_u128(1).to_string()));
        let out = run(&mut inner, &[]);
        assert!(out.contains("api users: set") && !out.contains(pw), "{out}");
        // a second user, then a changed password
        run(&mut inner, &["add", "Alex", "AlexPassword-67890"]);
        let out = run(&mut inner, &["add", "steve", "ChangedPassword-1"]);
        assert!(
            !out.contains("ChangedPassword") && !out.contains(pw),
            "{out}"
        );
        let users = &inner.station.settings["api"]["users"];
        assert_eq!(users.as_object().unwrap().len(), 2);
        assert_eq!(users[Uuid::from_u128(1).to_string()], "ChangedPassword-1");
        // refusals hold no password
        for bad in [
            vec!["add", "Steve", "short"],
            vec!["add", "nobody-here", "LongEnoughPassword1"],
            vec!["add", "Steve"],
            vec!["add"],
            vec!["frob", "Steve", "LongEnoughPassword1"],
        ] {
            let out = run(&mut inner, &bad);
            assert!(
                out.contains("§c") && !out.contains("LongEnoughPassword1"),
                "{bad:?}: {out}"
            );
        }
        let out = run(&mut inner, &["rm", "Steve"]);
        assert!(
            out.contains("removed") && !out.contains("ChangedPassword"),
            "{out}"
        );
        assert_eq!(
            inner.station.settings["api"]["users"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ignore_and_stalk_lists_are_edited_and_vr_ignore_is_the_same_list() {
        let (state, mut inner, dir) =
            state_in("names", json!({"visual_range": {"ignore": ["Old"]}}));
        // the old list is part of the one list
        assert!(said(names_for(&state, &mut inner, "ignore", &[])).contains("Old"));
        let out = said(names_for(
            &state,
            &mut inner,
            "ignore",
            &args(&["add", "Steve"]),
        ));
        assert!(out.contains("added to ignore"), "{out}");
        assert_eq!(state.cfg().ignore, ["Old", "Steve"]);
        assert!(
            said(names_for(
                &state,
                &mut inner,
                "ignore",
                &args(&["add", "steve"])
            ))
            .contains("already")
        );
        // vr ignore rm takes a name off both
        let out = said(edit_names(&state, &mut inner, "ignore", false, "Old"));
        assert!(out.contains("taken off"), "{out}");
        assert_eq!(state.cfg().ignore, ["Steve"]);
        assert!(state.cfg().visual_range.ignore.is_empty());
        assert!(said(edit_names(&state, &mut inner, "ignore", false, "Old")).contains("isn't on"));
        // stalk is its own list
        let out = said(names_for(
            &state,
            &mut inner,
            "stalk",
            &args(&["add", "Alex"]),
        ));
        assert!(out.contains("added to stalk"), "{out}");
        assert_eq!(state.cfg().stalk, ["Alex"]);
        assert_eq!(state.cfg().ignore, ["Steve"]);
        assert!(
            said(names_for(
                &state,
                &mut inner,
                "stalk",
                &args(&["add", "bad name"])
            ))
            .contains("§c")
        );
        assert!(
            said(names_for(&state, &mut inner, "stalk", &args(&["frob"])))
                .contains("use /pp stalk")
        );
        names_for(&state, &mut inner, "stalk", &args(&["rm", "alex"]));
        assert!(state.cfg().stalk.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn names_for(state: &State, inner: &mut crate::Guard<'_>, key: &'static str, a: &[String]) -> Vec<String> {
        super::names(state, inner, key, a)
    }

    #[test]
    fn queue_warnings_and_the_session_limit_are_settings() {
        let (state, mut inner, dir) = state_in("limits", json!({}));
        let qw = |inner: &mut crate::Guard<'_>, a: &[&str]| said(queue_warning(&state, inner, &args(a)));
        assert!(qw(&mut inner, &[]).contains("none"));
        qw(&mut inner, &["add", "5"]);
        qw(&mut inner, &["add", "50"]);
        assert_eq!(state.cfg().queue_warning, [50, 5]);
        assert!(qw(&mut inner, &["add", "5"]).contains("already"));
        assert!(qw(&mut inner, &["add", "0"]).contains("§c"));
        assert!(qw(&mut inner, &["add", "x"]).contains("a number"));
        qw(&mut inner, &["rm", "50"]);
        assert_eq!(state.cfg().queue_warning, [5]);
        assert!(qw(&mut inner, &["rm", "50"]).contains("isn't there"));
        let sl = |inner: &mut crate::Guard<'_>, a: &[&str]| said(session_limit(&state, inner, &args(a)));
        assert!(sl(&mut inner, &[]).contains("off"));
        assert!(sl(&mut inner, &["480"]).contains("480"));
        assert_eq!(state.cfg().session_limit.minutes, 480);
        sl(&mut inner, &["warn", "add", "30"]);
        assert_eq!(state.cfg().session_limit.warnings_min, [30, 10, 5, 1]);
        sl(&mut inner, &["warn", "rm", "1"]);
        assert_eq!(state.cfg().session_limit.warnings_min, [30, 10, 5]);
        assert!(sl(&mut inner, &["warn", "add", "0"]).contains("§c"));
        assert!(sl(&mut inner, &["99999"]).contains("§c"));
        assert_eq!(
            state.cfg().session_limit.minutes,
            480,
            "a bad value changes nothing"
        );
        assert!(sl(&mut inner, &["off"]).contains("off"));
        assert_eq!(state.cfg().session_limit.minutes, 0);
        assert!(sl(&mut inner, &["soon"]).contains("use /pp sessionlimit"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tasks_are_listed_added_and_removed_in_the_settings() {
        let (state, mut inner, dir) = state_in("tasks", json!({}));
        let me = Uuid::from_u128(5);
        let owner = Who {
            uuid: Some(me),
            owner: true,
            spectator: false,
        };
        let run = |inner: &mut crate::Guard<'_>, a: &[&str]| said(tasks(&state, inner, owner, &args(a)));
        assert!(run(&mut inner, &[]).contains("no tasks"));
        let out = run(&mut inner, &["add", "interval", "10m", "autoeat", "on"]);
        assert!(out.contains("task added"), "{out}");
        run(&mut inner, &["add", "event", "death", "status"]);
        run(&mut inner, &["add", "timed", "1h", "Say", "later"]);
        assert_eq!(state.cfg().tasks.len(), 3);
        let out = run(&mut inner, &["list"]);
        assert!(
            out.contains("1.") && out.contains("every 10m: autoeat on"),
            "{out}"
        );
        assert!(
            out.contains("on death: status") && out.contains("Say later"),
            "{out}"
        );
        assert!(run(&mut inner, &["add", "event", "death", "status"]).contains("already"));
        assert!(run(&mut inner, &["add", "interval", "1m", "restart"]).contains("§c"));
        assert!(run(&mut inner, &["add", "interval", "1s", "afk", "on"]).contains("§c"));
        assert_eq!(state.cfg().tasks.len(), 3);
        // bounded
        for i in 0..watch::MAX_TASKS {
            run(
                &mut inner,
                &["add", "interval", &format!("{}s", 100 + i), "look", "on"],
            );
        }
        assert_eq!(state.cfg().tasks.len(), watch::MAX_TASKS);
        assert!(run(&mut inner, &["add", "interval", "5h", "look", "on"]).contains("at most"));
        // removed by number; a timed one that ran goes the same way
        let first = state.cfg().tasks[0].clone();
        run(&mut inner, &["rm", "1"]);
        assert!(!state.cfg().tasks.contains(&first));
        assert!(run(&mut inner, &["rm", "99"]).contains("§c"));
        let saved = crate::station::Station::load(&state.cfg().chambers_file).unwrap();
        assert_eq!(
            saved.settings["tasks"].as_array().unwrap().len(),
            watch::MAX_TASKS - 1
        );
        assert!(run(&mut inner, &["frob"]).contains("use /pp tasks"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_an_owner_makes_a_task_and_it_keeps_who_did() {
        let (state, mut inner, dir) = owner_state("task_owner");
        let (steve, alex) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let who = |uuid, owner| Who {
            uuid: Some(uuid),
            owner,
            spectator: false,
        };
        let add = ["add", "interval", "1m", "afk", "on"];
        // alex is no owner: refused, nothing stored
        let out = said(tasks(&state, &mut inner, who(alex, false), &args(&add)));
        assert!(out.contains("only an owner"), "{out}");
        assert!(state.cfg().tasks.is_empty());
        // steve is: the task is his
        said(tasks(&state, &mut inner, who(steve, true), &args(&add)));
        let task = state.cfg().tasks[0].clone();
        assert_eq!(task.created_by, Some(steve));
        // and it is kept in the file with its maker
        let saved = crate::station::Station::load(&state.cfg().chambers_file).unwrap();
        assert!(saved.settings["tasks"][0]["created_by"].is_string());
        // it runs while he is an owner, and not when he no longer is
        let cfg = state.cfg();
        let allow = inner.attach_allow.clone();
        assert!(task_owner(&task, &inner.station, &cfg, &allow));
        let st = crate::station::Station {
            owners: Some(vec![alex]),
            ..Default::default()
        };
        assert!(!task_owner(&task, &st, &cfg, &allow), "no longer an owner");
        // a task of config.json (no maker) is the operator's
        let own = Task {
            created_by: None,
            ..task
        };
        assert!(task_owner(&own, &st, &cfg, &allow));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tasks_are_secret_settings_only_the_tasks_command_changes() {
        let (state, mut inner, dir) = owner_state("task_secret");
        let owner = Who {
            uuid: Some(Uuid::from_u128(1)),
            owner: true,
            spectator: false,
        };
        said(tasks(
            &state,
            &mut inner,
            owner,
            &args(&["add", "interval", "1m", "afk", "on"]),
        ));
        for as_owner in [false, true] {
            // neither read nor written nor wiped by set/unset
            let e = settings::set_as(&state, &mut inner, "tasks", "[]", as_owner).unwrap_err();
            assert!(e.contains("/pp tasks"), "{e}");
            assert!(settings::unset_as(&state, &mut inner, "tasks", as_owner).is_err());
        }
        assert_eq!(state.cfg().tasks.len(), 1);
        let tree = settings::tree(&state.base(), &inner.station.settings, &state.cfg());
        let shown = settings::entries(&tree, &inner.station.settings, &Default::default(), "tasks")
            .unwrap();
        assert_eq!(shown[0].value, "set", "masked");
        assert!(!tree.to_string().contains("afk on"), "{tree}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn say_refuses_what_gets_the_bot_kicked() {
        assert!(say_refusal("hello world").is_none());
        for bad in ["a\nb", "a\rb", "§ahello", "x\u{7f}", "x\u{0}"] {
            assert!(say_refusal(bad).is_some(), "{bad:?}");
        }
        assert!(say_refusal(&"x".repeat(MAX_SAY + 1)).is_some());
    }

    #[test]
    fn events_none_is_not_all() {
        assert_eq!(events_of("all"), Ok(vec![]));
        assert!(events_of("none").is_err());
        assert!(events_of("NONE").is_err());
        assert!(events_of(",").is_err(), "an empty list is all");
        assert!(events_of("").is_err());
        assert_eq!(events_of("death").unwrap().len(), 1);
    }

    #[test]
    fn a_huge_tab_page_neither_panics_nor_wraps() {
        let names: Vec<String> = (0..40).map(|i| format!("p{i}")).collect();
        let (lines, pages) = tab_page(&names, usize::MAX);
        assert!(lines.is_empty() && pages == 2);
        assert!(!tab_page(&names, 2).0.is_empty());
    }

    #[test]
    fn say_refusal_counts_utf16_units() {
        assert!(say_refusal(&"😀".repeat(128)).is_none());
        assert!(say_refusal(&"😀".repeat(129)).is_some());
    }

    #[test]
    fn parse_webhook_accepts_uppercase_verbs_and_never_leaks_url_on_swapped_args() {
        let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(matches!(parse_webhook(&args(&["LIST"])), Ok(HookCmd::List)));
        assert!(matches!(parse_webhook(&args(&["RESET"])), Ok(HookCmd::Reset)));
        assert!(matches!(parse_webhook(&args(&["RM", "1"])), Ok(HookCmd::Rm(0))));
        assert!(matches!(parse_webhook(&args(&["TEST", "1"])), Ok(HookCmd::Test(0))));
        let e = parse_webhook(&args(&[
            "add",
            "not-a-url",
            "events",
            "https://discord.com/api/webhooks/1/secrettoken",
        ]))
        .err()
        .unwrap();
        assert!(!e.contains("secrettoken"), "{e}");
    }

    #[test]
    fn tasks_refuse_non_owners_and_trailing_args_and_saturate_time() {
        let (state, mut inner, dir) = settings::tests::state_in("ops_tasks_auth", json!({}));
        let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let non_owner = Who {
            uuid: Some(Uuid::from_u128(1)),
            owner: false,
            spectator: false,
        };
        let owner = Who {
            uuid: Some(Uuid::from_u128(1)),
            owner: true,
            spectator: false,
        };
        assert_eq!(tasks(&state, &mut inner, non_owner, &args(&["list"])), owners_only());
        assert_eq!(tasks(&state, &mut inner, non_owner, &args(&["rm", "1"])), owners_only());
        assert!(tasks(&state, &mut inner, owner, &args(&["list", "extra"])).join(" ").contains("use /pp tasks"));
        assert!(tasks(&state, &mut inner, owner, &args(&["rm", "1", "extra"])).join(" ").contains("use /pp tasks"));
        let t = parse_task(&args(&["timed", "10m", "afk", "on"]), u64::MAX, None).unwrap();
        assert_eq!(t.when, When::Timed { at: u64::MAX });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn kick_reports_when_attach_is_off_or_empty() {
        let (mut state, _inner, dir) = settings::tests::state_in("ops_kick", json!({}));
        assert!(kick(&state, None).join(" ").contains("off"));
        state.attach = Some(azalea_attach::AttachPlugin::new("127.0.0.1:25570".parse().unwrap()).handle());
        assert!(kick(&state, None).join(" ").contains("nobody"));
        assert!(kick(&state, Some("nobody")).join(" ").contains("isn't attached"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
