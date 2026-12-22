//! Spectators and what the attach limits: who may watch the bot, the action
//! limiter for pilots who aren't owners, the chat history sent to a client
//! that joins, and the (experimental) coordinate obfuscation. The settings
//! are the config sections `spectators`, `action_limiter`, `chat_history`
//! and `coord_obf`; the commands that change them are here too.
//!
//! Owners are never limited and, unless `coord_obf.owners` is on, see real
//! coordinates. A change applies to the running attach at once ([`sync`]);
//! coordinate obfuscation only reaches clients that connect afterwards.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use azalea::Client;
use azalea_attach::{CoordObf, Limits};
use azalea_registry::builtin::ItemKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Inner, State,
    config::Config,
    ops::{err, say},
    pilot::Who,
    webhook::Event as Hook,
};

/// Most items the limiter may list.
const MAX_ITEMS: usize = 256;
/// The longest chat history, as `set_chat_history` caps it.
const MAX_HISTORY_SECONDS: u32 = 3600;
const MAX_HISTORY_MESSAGES: usize = 1000;
/// Most spectators at once.
pub const MAX_SPECTATORS: usize = 16;
/// How long a forced swap waits for the pilot to go.
const SWAP_WAIT: Duration = Duration::from_secs(10);
/// Random offsets, in chunks (16 blocks): 1 to 3.5 million blocks. Real
/// coordinates plus this must stay inside a block position's range.
const RANDOM_CHUNKS: std::ops::RangeInclusive<i32> = 62_500..=218_750;

/// Whether clients may watch the bot, and whether their camera follows it.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Spectators {
    /// Spectating at all: a pilot's `swap` and anyone joining as a spectator.
    pub enabled: bool,
    /// A spectator's camera is locked to the bot (`/pp playercam`).
    pub follow: bool,
}

impl Default for Spectators {
    fn default() -> Self {
        Self {
            enabled: true,
            follow: false,
        }
    }
}

/// What a pilot who isn't an owner may do. Everything is allowed until
/// `enabled`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ActionLimiter {
    pub enabled: bool,
    pub movement: bool,
    /// The farthest from `home` the pilot may go, in blocks. None: no limit.
    pub distance: Option<f64>,
    /// x and z the distance is from. None: the bot's home, else where the
    /// bot stood when the pilot got control.
    pub home: Option<[f64; 2]>,
    /// The lowest y the pilot may go to. None: no limit.
    pub min_y: Option<f64>,
    pub inventory: bool,
    pub breaking: bool,
    pub interact: bool,
    pub ender_chest: bool,
    pub use_item: bool,
    pub book_signing: bool,
    pub chat: bool,
    pub server_commands: bool,
    pub respawn: bool,
    /// Item ids that can't be used, placed or dropped.
    pub items: Vec<String>,
}

impl Default for ActionLimiter {
    fn default() -> Self {
        Self {
            enabled: false,
            movement: true,
            distance: None,
            home: None,
            min_y: None,
            inventory: true,
            breaking: true,
            interact: true,
            ender_chest: true,
            use_item: true,
            book_signing: true,
            chat: true,
            server_commands: true,
            respawn: true,
            items: Vec::new(),
        }
    }
}

/// An item id as stored: lowercase, without `minecraft:`.
fn item_id(text: &str) -> String {
    let t = text.trim().to_ascii_lowercase();
    t.strip_prefix("minecraft:").unwrap_or(&t).to_owned()
}

impl ActionLimiter {
    pub fn check(&self) -> Result<(), String> {
        let ok = |v: f64| v.is_finite() && v.abs() <= 30_000_000.0;
        if let Some(d) = self.distance
            && !(d.is_finite() && d > 0.0 && d <= 30_000_000.0)
        {
            return Err("action_limiter.distance must be over 0 blocks (off is none)".to_owned());
        }
        if self.home.is_some_and(|h| !h.iter().all(|v| ok(*v))) {
            return Err("action_limiter.home must be an x and a z within the world".to_owned());
        }
        if self
            .min_y
            .is_some_and(|y| !(y.is_finite() && y.abs() <= 2048.0))
        {
            return Err("action_limiter.min_y must be between -2048 and 2048".to_owned());
        }
        if self.items.len() > MAX_ITEMS {
            return Err(format!(
                "action_limiter.items holds at most {MAX_ITEMS} items"
            ));
        }
        self.kinds().map(|_| ())
    }

    fn kinds(&self) -> Result<Vec<ItemKind>, String> {
        let mut out = Vec::new();
        for name in &self.items {
            let kind: ItemKind = item_id(name)
                .parse()
                .map_err(|()| format!("action_limiter.items: {name:?} is not an item id"))?;
            if !out.contains(&kind) {
                out.push(kind);
            }
        }
        Ok(out)
    }

    /// The policy for a pilot who isn't an owner. `bot_home` (x, z) is the
    /// centre of the distance when `home` is unset.
    pub fn limits(&self, bot_home: Option<(f64, f64)>) -> Limits {
        if !self.enabled {
            return Limits::unrestricted();
        }
        Limits {
            allow_movement: self.movement,
            movement_distance: self.distance,
            movement_home: self.home.map(|h| (h[0], h[1])).or(bot_home),
            movement_min_y: self.min_y,
            allow_inventory: self.inventory,
            allow_block_breaking: self.breaking,
            allow_interact: self.interact,
            allow_ender_chest: self.ender_chest,
            allow_use_item: self.use_item,
            allow_book_signing: self.book_signing,
            allow_chat: self.chat,
            allow_server_commands: self.server_commands,
            allow_respawn: self.respawn,
            items_blacklist: self.kinds().unwrap_or_default(),
        }
    }
}

/// The chat the bot kept and sends to a client that joins.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChatHistory {
    pub enabled: bool,
    /// How far back, in seconds.
    pub seconds: u32,
    /// The most messages.
    pub max: usize,
    /// Spectators get it too.
    pub spectators: bool,
}

impl Default for ChatHistory {
    fn default() -> Self {
        Self {
            enabled: false,
            seconds: 300,
            max: 100,
            spectators: true,
        }
    }
}

impl ChatHistory {
    pub fn check(&self) -> Result<(), String> {
        if !(1..=MAX_HISTORY_SECONDS).contains(&self.seconds) {
            return Err(format!(
                "chat_history.seconds must be 1 to {MAX_HISTORY_SECONDS}"
            ));
        }
        if !(1..=MAX_HISTORY_MESSAGES).contains(&self.max) {
            return Err(format!(
                "chat_history.max must be 1 to {MAX_HISTORY_MESSAGES}"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ObfMode {
    #[default]
    Off,
    Constant,
}

/// Experimental coordinate obfuscation: x and z shifted by a constant.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CoordObfConfig {
    pub mode: ObfMode,
    /// Multiples of 16. Never shown in chat.
    pub offset_x: i32,
    pub offset_z: i32,
    /// Owners get shifted coordinates too.
    pub owners: bool,
}

impl CoordObfConfig {
    pub fn check(&self) -> Result<(), String> {
        CoordObf::constant(self.offset_x, self.offset_z)
            .map(|_| ())
            .map_err(|e| format!("coord_obf: {e}"))
    }

    /// What clients get: off, or the constant shift.
    pub fn mode(&self) -> CoordObf {
        match self.mode {
            ObfMode::Off => CoordObf::Off,
            ObfMode::Constant => {
                CoordObf::constant(self.offset_x, self.offset_z).unwrap_or(CoordObf::Off)
            }
        }
    }
}

/// A random offset far from spawn: each axis a multiple of 16 between 1 and
/// 3.5 million blocks out, either way (the library caps offsets near there).
fn random_offsets(mut pick: impl FnMut(std::ops::RangeInclusive<i32>) -> i32) -> (i32, i32) {
    let mut axis = || {
        let chunks = pick(RANDOM_CHUNKS);
        let sign = if pick(0..=1) == 0 { -1 } else { 1 };
        sign * chunks * 16
    };
    (axis(), axis())
}

/// What the guest code remembers between ticks.
#[derive(Default)]
pub struct Guests {
    /// Owners that have a policy of their own for the limiter.
    limit_owners: HashSet<Uuid>,
    /// Last bot home sent to the action limiter.
    last_home: Option<(f64, f64)>,
    /// Current owners for obfuscation comparison.
    obf_owners: HashSet<Uuid>,
    /// Every client ever given a per-client obfuscation policy (never dropped,
    /// so former owners never get stuck on stale offsets or `Off`).
    obf_clients: HashSet<Uuid>,
    /// The spectators last seen, for the join and leave events.
    seen: HashMap<Uuid, String>,
    /// A spectator waiting to take control once the pilot has gone.
    swap: Option<(Uuid, Instant)>,
}

fn bot_home(inner: &Inner) -> Option<(f64, f64)> {
    inner
        .home
        .as_ref()
        .map(|h| (f64::from(h.pos.x) + 0.5, f64::from(h.pos.z) + 0.5))
}

/// Who may spectate: those on the spectator list and the pilots' list, if
/// spectating is on.
pub fn sync_allow(state: &State, inner: &Inner, cfg: &Config) {
    let Some(handle) = &state.attach else {
        return;
    };
    if cfg.spectators.enabled {
        handle.set_spectator_allow(
            inner
                .spectator_allow
                .iter()
                .chain(inner.attach_allow.iter())
                .copied(),
        );
    } else {
        handle.set_spectator_allow([]);
    }
}

/// Make the attach follow `live`: the limiter (an owner is never limited),
/// the chat history, the obfuscation and the camera. `old` is the config
/// before, if there was one: what didn't change isn't set again.
pub fn sync(state: &State, inner: &mut Inner, old: Option<&Config>, live: &Config) {
    let Some(handle) = &state.attach else {
        return;
    };
    if old.is_none_or(|o| o.spectators.enabled != live.spectators.enabled) {
        sync_allow(state, inner, live);
        if !live.spectators.enabled {
            inner.guests.swap = None;
        }
    }
    let owners: HashSet<Uuid> = crate::owner::owners(&inner.station, live, &inner.attach_allow)
        .into_iter()
        .collect();
    let home = bot_home(inner);
    if old.is_none_or(|o| o.action_limiter != live.action_limiter)
        || inner.guests.limit_owners != owners
        || inner.guests.last_home != home
    {
        handle.set_limits(None, live.action_limiter.limits(home));
        for owner in &owners {
            handle.set_limits(Some(*owner), Limits::unrestricted());
        }
        for gone in inner.guests.limit_owners.difference(&owners) {
            handle.clear_limits(*gone);
        }
        inner.guests.limit_owners.clone_from(&owners);
        inner.guests.last_home = home;
    }
    let obf = live.coord_obf.mode();
    let obf_changed = old.is_none_or(|o| o.coord_obf != live.coord_obf);
    let owners_obf = if live.coord_obf.owners {
        obf
    } else {
        CoordObf::Off
    };
    if obf_changed || inner.guests.obf_owners != owners {
        handle.set_coord_obfuscation_experimental(None, obf);
        if owners_obf != obf {
            inner.guests.obf_clients.extend(&owners);
        }
        for uuid in &inner.guests.obf_clients {
            let mode = if owners.contains(uuid) {
                owners_obf
            } else {
                obf
            };
            handle.set_coord_obfuscation_experimental(Some(*uuid), mode);
        }
        inner.guests.obf_owners = owners;
    }
    if old.is_none_or(|o| o.chat_history != live.chat_history) {
        let c = &live.chat_history;
        if c.enabled {
            handle.set_chat_history(c.seconds, c.max, c.spectators);
        } else {
            handle.set_chat_history(0, 0, false);
        }
    }
    if old.is_none_or(|o| o.spectators.follow != live.spectators.follow) {
        handle.set_spectator_follow(live.spectators.follow);
    }
    if old.is_some_and(|o| o.spectators.enabled && !live.spectators.enabled) {
        for s in handle.spectators() {
            handle.detach_spectator(s.uuid);
        }
    }
}

/// Every tick: spectators who came or went (told to the webhooks and the
/// people attached), and a forced swap waiting for the pilot to go.
pub fn watch(state: &State, inner: &mut Inner) {
    let Some(handle) = &state.attach else {
        return;
    };
    let list = handle.spectators();
    let unchanged = list.len() == inner.guests.seen.len()
        && inner
            .guests
            .seen
            .iter()
            .all(|(u, n)| list.iter().any(|s| s.uuid == *u && s.name == *n));
    if !unchanged {
        let now: HashMap<Uuid, String> = list.into_iter().map(|s| (s.uuid, s.name)).collect();
        let before = std::mem::replace(&mut inner.guests.seen, now);
        for (uuid, name) in &inner.guests.seen {
            if !before.contains_key(uuid) {
                spectator_event(state, *uuid, name, true);
            }
        }
        for (uuid, name) in &before {
            if !inner.guests.seen.contains_key(uuid) {
                spectator_event(state, *uuid, name, false);
            }
        }
    }
    if let Some((uuid, since)) = inner.guests.swap {
        let still_here = inner.guests.seen.contains_key(&uuid) && inner.attach_allow.contains(&uuid);
        let gone = handle.attached().is_none();
        if !still_here || since.elapsed() > SWAP_WAIT || (gone && handle.take_control(uuid)) {
            inner.guests.swap = None;
        }
    }
}

fn spectator_event(state: &State, uuid: Uuid, name: &str, joined: bool) {
    println!(
        "{name} {} as a spectator",
        if joined { "joined" } else { "left" }
    );
    state.hooks.send(Hook::Spectator {
        player: name.to_owned(),
        uuid,
        joined,
    });
    if let Some(handle) = &state.attach {
        handle.notice(format!(
            "§b[pp] §f{name} §7{} watching",
            if joined { "is" } else { "stopped" }
        ));
    }
}

// commands

pub use crate::ops::{Lookup, NameOf};

fn onoff(word: &str) -> Option<bool> {
    crate::pilot::onoff(word).map(|v| v == "true")
}

fn state_word(on: bool) -> &'static str {
    if on { "§aon" } else { "§coff" }
}

fn set(state: &State, inner: &mut crate::Guard<'_>, path: &str, value: Value) -> Result<(), String> {
    crate::settings::set_raw(state, inner, path, value)
}

/// `swap`: a pilot becomes a spectator and the bot resumes; a spectator on
/// the pilots' list takes control (`force`: an owner drops the pilot first).
pub fn swap(state: &State, inner: &mut Inner, who: Who, force: bool) -> Vec<String> {
    let Some(handle) = &state.attach else {
        return err("attaching is off in the config");
    };
    let Some(me) = who.uuid else {
        return err("only a connected player can swap");
    };
    if !who.spectator {
        if !state.cfg().spectators.enabled {
            return err("spectating is off: an owner says /pp spectator on");
        }
        return if handle.attached().is_some_and(|a| a.uuid == me) && handle.spectate() {
            say("you watch now and the bot has control: /pp swap takes it back")
        } else {
            err("you aren't in control")
        };
    }
    if !inner.attach_allow.contains(&me) {
        return err("you may only watch, not take control");
    }
    match handle.attached() {
        Some(a) if a.uuid == me => err("you are already in control"),
        Some(a) => {
            if !force {
                return err(format!(
                    "{} has control: an owner may say /pp swap force",
                    a.name
                ));
            }
            if !who.owner {
                return crate::ops::owners_only();
            }
            handle.detach();
            inner.guests.swap = Some((me, Instant::now()));
            say(format!("{} is dropped and you take control", a.name))
        }
        None if handle.take_control(me) => say("taking control"),
        None => err("couldn't take control"),
    }
}

/// `spectate` and `detach`: a pilot becomes a spectator.
pub fn spectate(state: &State, inner: &mut Inner, who: Who) -> Vec<String> {
    if who.spectator {
        return say("you are watching already: /pp swap takes control");
    }
    swap(state, inner, who, false)
}

/// `playercam [on|off]`: spectators' camera follows the bot, or flies free.
pub fn playercam(state: &State, inner: &mut crate::Guard<'_>, on: Option<bool>) -> Vec<String> {
    let on = on.unwrap_or(!state.cfg().spectators.follow);
    match set(state, inner, "spectators.follow", json!(on)) {
        Ok(()) => say(format!(
            "playercam {}§f: spectators {}",
            state_word(on),
            if on {
                "follow the bot's view"
            } else {
                "fly free"
            }
        )),
        Err(e) => err(e),
    }
}

fn spectator_by(handle: &azalea_attach::AttachHandle, word: &str) -> Option<(Uuid, String)> {
    let want_uuid = word.parse::<Uuid>().ok();
    handle
        .spectators()
        .into_iter()
        .find(|s| s.name.eq_ignore_ascii_case(word) || want_uuid == Some(s.uuid))
        .map(|s| (s.uuid, s.name))
}

/// Disconnect the spectator `word` names. `None` if there is none.
pub fn kick_spectator(state: &State, word: &str) -> Option<String> {
    let handle = state.attach.as_ref()?;
    let (uuid, name) = spectator_by(handle, word)?;
    handle.detach_spectator(uuid);
    println!("spectator dropped: {name} (asked in game)");
    Some(name)
}

/// The spectator-only list is in station.json; the effective list adds the
/// pilots'.
fn edit_allow(
    state: &State,
    inner: &mut crate::Guard<'_>,
    player: Uuid,
    add: bool,
) -> Result<bool, &'static str> {
    let mut list = inner.spectator_allow.clone();
    let changed = if add {
        list.insert(player)
    } else {
        list.remove(&player)
    };
    if !changed {
        return Ok(false);
    }
    let mut next = inner.station.clone();
    next.spectator_allow = Some(list.clone());
    crate::admin::commit(state, inner, next)?;
    inner.spectator_allow = list;
    sync_allow(state, inner, &state.cfg());
    println!(
        "spectator list: {} {player}",
        if add { "added" } else { "removed" }
    );
    Ok(changed)
}

/// `spectator`: `on|off`, `list`, `whitelist [add|rm <name>]`, `kick <name>`.
pub fn spectator_with(
    state: &State,
    inner: &mut crate::Guard<'_>,
    who: Who,
    args: &[String],
    lookup: Lookup,
    name_of: NameOf,
) -> Vec<String> {
    let cfg = state.cfg();
    let Some(handle) = &state.attach else {
        return err("attaching is off in the config");
    };
    let verb = args.first().map(|a| a.to_lowercase());
    let mutating = !matches!(verb.as_deref(), None | Some("list"));
    if mutating && !who.owner {
        return crate::ops::owners_only();
    }
    let usage = || err("use /pp spectator [on|off|list|kick <name>|whitelist [add|rm <name>]]");
    let second = args.get(1).map(|a| a.to_lowercase());
    match (verb.as_deref(), second.as_deref()) {
        (None, _) => {
            let max = cfg.attach.as_ref().map_or(0, |a| a.max_spectators);
            say(format!(
                "spectating {} §7· §f{} watching §7(at most {max}) · playercam {}",
                state_word(cfg.spectators.enabled),
                handle.spectators().len(),
                state_word(cfg.spectators.follow)
            ))
        }
        (Some("list"), None) => {
            let list = handle.spectators();
            if list.is_empty() {
                return say("nobody is watching");
            }
            let names: Vec<String> = list.into_iter().map(|s| s.name).collect();
            vec![
                format!("§b[pp] §fwatching §7({})", names.len()),
                format!("§f{}", names.join(", ")),
            ]
        }
        (Some(w), None) if onoff(w).is_some() => {
            let on = onoff(w).unwrap_or(true);
            match set(state, inner, "spectators.enabled", json!(on)) {
                Ok(()) => say(format!("spectating {}", state_word(on))),
                Err(e) => err(e),
            }
        }
        (Some("kick"), Some(_)) if args.len() == 2 => match kick_spectator(state, &args[1]) {
            Some(name) => say(format!("{name} dropped")),
            None => say(format!("{} isn't watching", args[1])),
        },
        (Some("whitelist" | "wl"), None) | (Some("whitelist" | "wl"), Some("list")) => {
            let mut names: Vec<String> = inner
                .spectator_allow
                .iter()
                .map(|u| name_of(*u).unwrap_or_else(|| u.to_string()))
                .collect();
            names.sort();
            vec![
                format!("§b[pp] §fmay only watch §7({})", names.len()),
                format!("§f{}", names.join(", ")),
            ]
        }
        (Some("whitelist" | "wl"), Some(v @ ("add" | "rm" | "remove" | "del")))
            if args.len() == 3 =>
        {
            let word = &args[2];
            let add = v == "add";
            let Some(player) = lookup(inner, word) else {
                return err(format!("{word} isn't online here: use their UUID"));
            };
            match edit_allow(state, inner, player, add) {
                Ok(true) => say(format!(
                    "{word} {}",
                    if add {
                        "may watch the bot"
                    } else {
                        "may no longer watch the bot"
                    }
                )),
                Ok(false) => say(format!(
                    "{word} was {}",
                    if add { "already on it" } else { "not on it" }
                )),
                Err(e) => err(e),
            }
        }
        _ => usage(),
    }
}

pub fn spectator(
    bot: &Client,
    state: &State,
    inner: &mut crate::Guard<'_>,
    who: Who,
    args: &[String],
) -> Vec<String> {
    spectator_with(
        state,
        inner,
        who,
        args,
        &|inner, w| crate::admin::player(bot, inner, w),
        &|u| crate::pull::name_of(bot, u),
    )
}

fn number(word: &str) -> Option<f64> {
    word.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// What a limiter command changes.
#[derive(Debug, PartialEq)]
pub enum LimitEdit {
    Show,
    Set(&'static str, Value),
    /// The distance's centre where the bot stands.
    HomeHere,
    Items(ItemsOp, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemsOp {
    List,
    Add,
    Del,
    Clear,
}

const LIMITER_USAGE: &str = "use /pp actionlimiter [on|off|movement|distance|home|miny|inventory|\
     breaking|interact|enderchest|useitem|booksigning|chat|servercommands|respawn|items ...]";

/// The limiter command words as a change; the error is a usage line.
pub fn limit_edit(args: &[String]) -> Result<LimitEdit, &'static str> {
    use LimitEdit::{HomeHere, Items, Set, Show};
    let l: Vec<String> = args.iter().map(|a| a.to_lowercase()).collect();
    let l: Vec<&str> = l.iter().map(String::as_str).collect();
    let flag = |path, w: &str| {
        onoff(w)
            .map(|on| Set(path, json!(on)))
            .ok_or("use /pp actionlimiter <setting> on|off")
    };
    match l.as_slice() {
        [] => Ok(Show),
        [w] if onoff(w).is_some() => flag("action_limiter.enabled", w),
        ["movement", w] => flag("action_limiter.movement", w),
        ["inventory", w] => flag("action_limiter.inventory", w),
        ["breaking", w] => flag("action_limiter.breaking", w),
        ["interact", w] => flag("action_limiter.interact", w),
        ["enderchest", w] => flag("action_limiter.ender_chest", w),
        ["useitem", w] => flag("action_limiter.use_item", w),
        ["booksigning", w] => flag("action_limiter.book_signing", w),
        ["chat", w] => flag("action_limiter.chat", w),
        ["servercommands", w] => flag("action_limiter.server_commands", w),
        ["respawn", w] => flag("action_limiter.respawn", w),
        ["distance", "off" | "none"] => Ok(Set("action_limiter.distance", Value::Null)),
        ["distance", n] => number(n)
            .map(|n| Set("action_limiter.distance", json!(n)))
            .ok_or("use /pp actionlimiter distance <blocks>|off"),
        ["miny", "off" | "none"] => Ok(Set("action_limiter.min_y", Value::Null)),
        ["miny", y] => number(y)
            .map(|y| Set("action_limiter.min_y", json!(y)))
            .ok_or("use /pp actionlimiter miny <y>|off"),
        ["home", "here"] => Ok(HomeHere),
        ["home", "bot" | "off" | "none"] => Ok(Set("action_limiter.home", Value::Null)),
        ["home", x, z] => match (number(x), number(z)) {
            (Some(x), Some(z)) => Ok(Set("action_limiter.home", json!([x, z]))),
            _ => Err("use /pp actionlimiter home here|bot|<x> <z>"),
        },
        ["items"] | ["items", "list"] => Ok(Items(ItemsOp::List, String::new())),
        ["items", "clear"] => Ok(Items(ItemsOp::Clear, String::new())),
        ["items", "add", item] => Ok(Items(ItemsOp::Add, (*item).to_owned())),
        ["items", "rm" | "remove" | "del", item] => Ok(Items(ItemsOp::Del, (*item).to_owned())),
        _ => Err(LIMITER_USAGE),
    }
}

fn limiter_header(cfg: &Config) -> String {
    format!(
        "§b[pp] §faction limiter {} §7(owners are never limited)",
        state_word(cfg.action_limiter.enabled)
    )
}

fn limiter_lines(cfg: &Config) -> Vec<String> {
    let a = &cfg.action_limiter;
    let yes = |b: bool| if b { "§aok" } else { "§cno" };
    let num = |v: Option<f64>| v.map_or_else(|| "none".to_owned(), |v| format!("{v}"));
    let home = a
        .home
        .map_or_else(|| "bot home".to_owned(), |h| format!("{} {}", h[0], h[1]));
    vec![
        limiter_header(cfg),
        format!(
            "§7movement {} §7· distance §f{} §7from §f{home} §7· miny §f{}",
            yes(a.movement),
            num(a.distance),
            num(a.min_y)
        ),
        format!(
            "§7inventory {} §7breaking {} §7interact {} §7enderchest {} §7useitem {} §7booksigning {}",
            yes(a.inventory),
            yes(a.breaking),
            yes(a.interact),
            yes(a.ender_chest),
            yes(a.use_item),
            yes(a.book_signing)
        ),
        format!(
            "§7chat {} §7servercommands {} §7respawn {} §7items §f{}",
            yes(a.chat),
            yes(a.server_commands),
            yes(a.respawn),
            a.items.len()
        ),
    ]
}

/// `actionlimiter` (owners): what a pilot who isn't an owner may do.
/// `here` is where the bot stands (x, z).
pub fn limiter_with(
    state: &State,
    inner: &mut crate::Guard<'_>,
    args: &[String],
    here: Option<(f64, f64)>,
) -> Vec<String> {
    let cfg = state.cfg();
    let edit = match limit_edit(args) {
        Ok(e) => e,
        Err(u) => return err(u),
    };
    let result = match edit {
        LimitEdit::Show => return limiter_lines(&cfg),
        LimitEdit::Set(path, value) => set(state, inner, path, value),
        LimitEdit::HomeHere => match here {
            Some((x, z)) => set(state, inner, "action_limiter.home", json!([x, z])),
            None => return err("the bot isn't in a world"),
        },
        LimitEdit::Items(op, item) => {
            let mut items = cfg.action_limiter.items.clone();
            let id = item_id(&item);
            match op {
                ItemsOp::List => {
                    return if items.is_empty() {
                        say("no limited items")
                    } else {
                        vec![
                            format!("§b[pp] §flimited items §7({})", items.len()),
                            format!("§f{}", items.join(", ")),
                        ]
                    };
                }
                ItemsOp::Clear => items.clear(),
                ItemsOp::Add if items.iter().any(|i| item_id(i) == id) => {
                    return say(format!("{id} is limited already"));
                }
                ItemsOp::Add => items.push(id),
                ItemsOp::Del if !items.iter().any(|i| item_id(i) == id) => {
                    return say(format!("{id} isn't limited"));
                }
                ItemsOp::Del => items.retain(|i| item_id(i) != id),
            }
            set(state, inner, "action_limiter.items", json!(items))
        }
    };
    match result {
        Ok(()) => vec!["§b[pp] §fsaved".to_owned(), limiter_header(&state.cfg())],
        Err(e) => err(e),
    }
}

pub fn limiter(bot: &Client, state: &State, inner: &mut crate::Guard<'_>, args: &[String]) -> Vec<String> {
    let here = bot.position().ok().map(|p| (p.x, p.z));
    limiter_with(state, inner, args, here)
}

/// `chathistory` (owners): `on|off`, `seconds <n>`, `max <n>`,
/// `spectators on|off`.
pub fn history(state: &State, inner: &mut crate::Guard<'_>, args: &[String]) -> Vec<String> {
    let l: Vec<String> = args.iter().map(|a| a.to_lowercase()).collect();
    let l: Vec<&str> = l.iter().map(String::as_str).collect();
    let usage = || err("use /pp chathistory [on|off|seconds <n>|max <n>|spectators on|off]");
    let edit = match l.as_slice() {
        [] => {
            let c = state.cfg().chat_history.clone();
            return say(format!(
                "chat history {} §7· last §f{} s §7· at most §f{} §7· spectators {}",
                state_word(c.enabled),
                c.seconds,
                c.max,
                state_word(c.spectators)
            ));
        }
        [w] if onoff(w).is_some() => ("chat_history.enabled", json!(onoff(w))),
        ["seconds", n] => match n.parse::<u32>() {
            Ok(n) => ("chat_history.seconds", json!(n)),
            Err(_) => return usage(),
        },
        ["max", n] => match n.parse::<usize>() {
            Ok(n) => ("chat_history.max", json!(n)),
            Err(_) => return usage(),
        },
        ["spectators", w] if onoff(w).is_some() => ("chat_history.spectators", json!(onoff(w))),
        _ => return usage(),
    };
    match set(state, inner, edit.0, edit.1) {
        Ok(()) => say("saved"),
        Err(e) => err(e),
    }
}

/// `coordobf` (owners, experimental): `off`, `constant <x> <z>`, `random`,
/// `owners on|off`. The offsets are never said in chat.
pub fn coord_obf(state: &State, inner: &mut crate::Guard<'_>, args: &[String]) -> Vec<String> {
    const NOTE: &str = "§7experimental: only clients that connect after the change";
    let l: Vec<String> = args.iter().map(|a| a.to_lowercase()).collect();
    let l: Vec<&str> = l.iter().map(String::as_str).collect();
    let cur = state.cfg().coord_obf.clone();
    let next = match l.as_slice() {
        [] => {
            return vec![
                format!(
                    "§b[pp] §fcoordinate obfuscation (EXPERIMENTAL) {} §7· owners {}",
                    match cur.mode {
                        ObfMode::Off => "§coff",
                        ObfMode::Constant => "§aconstant offset (hidden)",
                    },
                    state_word(cur.owners)
                ),
                NOTE.to_owned(),
            ];
        }
        ["off"] => CoordObfConfig {
            mode: ObfMode::Off,
            ..cur
        },
        ["constant", x, z] => match (x.parse::<i32>(), z.parse::<i32>()) {
            (Ok(x), Ok(z)) => {
                if let Err(e) = CoordObf::constant(x, z) {
                    return err(e);
                }
                CoordObfConfig {
                    mode: ObfMode::Constant,
                    offset_x: x,
                    offset_z: z,
                    ..cur
                }
            }
            _ => return err("use /pp coordobf constant <x> <z> (whole numbers, multiples of 16)"),
        },
        ["random"] => {
            let mut rng = rand::rng();
            let (x, z) = random_offsets(|r| rand::RngExt::random_range(&mut rng, r));
            CoordObfConfig {
                mode: ObfMode::Constant,
                offset_x: x,
                offset_z: z,
                ..cur
            }
        }
        ["owners", w] if onoff(w).is_some() => CoordObfConfig {
            owners: onoff(w).unwrap_or(false),
            ..cur
        },
        _ => return err("use /pp coordobf off | constant <x> <z> | random | owners on|off"),
    };
    match set(state, inner, "coord_obf", json!(next)) {
        Ok(()) => vec![
            format!(
                "§b[pp] §fcoordinate obfuscation (EXPERIMENTAL) {}",
                match next.mode {
                    ObfMode::Off => "§coff",
                    ObfMode::Constant => "§aon§f, offset hidden",
                }
            ),
            NOTE.to_owned(),
        ],
        Err(e) => err(e),
    }
}

#[cfg(test)]
mod tests {
    use azalea_attach::AttachPlugin;
    use serde_json::json;

    use super::*;
    use crate::settings::tests::state_in;

    const STEVE: u128 = 1;
    const ALEX: u128 = 2;
    const BOB: u128 = 3;

    fn u(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn names(n: Uuid) -> Option<String> {
        [("Steve", STEVE), ("Alex", ALEX), ("Bob", BOB)]
            .iter()
            .find(|(_, k)| u(*k) == n)
            .map(|(name, _)| (*name).to_owned())
    }

    fn lookup(_: &Inner, word: &str) -> Option<Uuid> {
        [("steve", STEVE), ("alex", ALEX), ("bob", BOB)]
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(word))
            .map(|(_, k)| u(*k))
            .or_else(|| word.parse().ok())
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    fn said(lines: Vec<String>) -> String {
        lines.join("\n")
    }

    /// Steve owns the bot; Alex may drive; Bob may only watch.
    fn setup(name: &str, extra: Value) -> (State, crate::Guard<'static>, String) {
        let mut file = json!({"attach": {"bind": "127.0.0.1:25570",
            "allow": [u(STEVE), u(ALEX)], "spectator_allow": [u(BOB)]}});
        crate::settings::merge(&mut file, &extra);
        let (mut state, mut inner, dir) = state_in(name, file);
        state.attach = Some(AttachPlugin::new("127.0.0.1:25570".parse().unwrap()).handle());
        let cfg = state.cfg();
        inner.attach_allow = [u(STEVE), u(ALEX)].into();
        inner.spectator_allow = [u(BOB)].into();
        sync(&state, &mut inner, None, &cfg);
        (state, inner, dir)
    }

    fn pilot(n: u128, owner: bool, spectator: bool) -> Who {
        Who {
            uuid: Some(u(n)),
            owner,
            spectator,
        }
    }

    fn handle(state: &State) -> &azalea_attach::AttachHandle {
        state.attach.as_ref().unwrap()
    }

    fn spectators(state: &State, inner: &mut crate::Guard<'_>, who: Who, a: &[&str]) -> String {
        said(spectator_with(state, inner, who, &args(a), &lookup, &names))
    }

    #[test]
    fn the_sections_are_checked() {
        let c = |v: Value| Config::parse_live(v);
        assert!(
            c(
                json!({"action_limiter": {"enabled": true, "distance": 50, "min_y": -60,
            "items": ["minecraft:TNT", "ender_pearl"], "home": [10, -20]}})
            )
            .is_ok()
        );
        for bad in [
            json!({"action_limiter": {"distance": 0}}),
            json!({"action_limiter": {"distance": -5}}),
            json!({"action_limiter": {"min_y": 99999}}),
            json!({"action_limiter": {"home": [1e12, 0]}}),
            json!({"action_limiter": {"items": ["not_an_item"]}}),
            json!({"action_limiter": {"movment": false}}),
            json!({"chat_history": {"seconds": 0}}),
            json!({"chat_history": {"seconds": 3601}}),
            json!({"chat_history": {"max": 0}}),
            json!({"chat_history": {"max": 1001}}),
            json!({"coord_obf": {"mode": "constant", "offset_x": 8}}),
            json!({"coord_obf": {"mode": "constant", "offset_z": -17}}),
            json!({"coord_obf": {"offset_x": 160_000_000}}),
            json!({"coord_obf": {"mode": "random"}}),
            json!({"attach": {"bind": "127.0.0.1:1", "max_spectators": 0}}),
            json!({"attach": {"bind": "127.0.0.1:1", "max_spectators": 17}}),
        ] {
            assert!(c(bad.clone()).is_err(), "{bad}");
        }
        let many: Vec<String> = (0..MAX_ITEMS + 1).map(|_| "tnt".to_owned()).collect();
        assert!(c(json!({"action_limiter": {"items": many}})).is_err());
        assert!(
            c(json!({"coord_obf": {"mode": "constant", "offset_x": 160, "offset_z": -320}}))
                .is_ok()
        );
    }

    #[test]
    fn the_limits_follow_the_section() {
        let off = ActionLimiter::default();
        assert!(off.limits(Some((1.0, 2.0))).is_unrestricted());
        let on = ActionLimiter {
            enabled: true,
            movement: false,
            distance: Some(50.0),
            min_y: Some(-60.0),
            chat: false,
            items: vec!["minecraft:TNT".into(), "tnt".into(), "ender_pearl".into()],
            ..ActionLimiter::default()
        };
        let l = on.limits(Some((1.5, 2.5)));
        assert!(!l.allow_movement && !l.allow_chat);
        assert!(l.allow_inventory && l.allow_respawn && l.allow_use_item);
        assert_eq!(l.movement_distance, Some(50.0));
        assert_eq!(l.movement_min_y, Some(-60.0));
        assert_eq!(l.movement_home, Some((1.5, 2.5)), "the bot's home");
        assert_eq!(l.items_blacklist, [ItemKind::Tnt, ItemKind::EnderPearl]);
        let own = ActionLimiter {
            home: Some([10.0, -20.0]),
            ..on
        };
        assert_eq!(
            own.limits(Some((1.5, 2.5))).movement_home,
            Some((10.0, -20.0))
        );
    }

    #[test]
    fn an_owner_is_never_limited() {
        let (state, mut inner, dir) = setup(
            "limits",
            json!({"action_limiter": {"enabled": true, "movement": false, "chat": false}}),
        );
        let h = handle(&state);
        // Steve is the first allowed entry: the owner
        assert!(h.limits(u(STEVE)).is_unrestricted());
        assert!(!h.limits(u(ALEX)).allow_movement);
        assert!(!h.limits(u(BOB)).allow_chat);
        assert!(!h.limits(u(99)).allow_chat, "a stranger gets the default");
        // another owner is unlimited at once
        let cfg = state.cfg();
        inner.station.owners = Some(vec![u(STEVE), u(ALEX)]);
        sync(&state, &mut inner, Some(&cfg), &cfg);
        assert!(h.limits(u(ALEX)).is_unrestricted());
        // and limited again when no longer one
        inner.station.owners = Some(vec![u(STEVE)]);
        sync(&state, &mut inner, Some(&cfg), &cfg);
        assert!(!h.limits(u(ALEX)).allow_movement);
        // off: nobody is limited
        let live = Config::parse_live(json!({"attach": {"bind": "127.0.0.1:25570"}})).unwrap();
        sync(&state, &mut inner, Some(&cfg), &live);
        assert!(h.limits(u(ALEX)).is_unrestricted());
        assert!(h.limits(u(BOB)).is_unrestricted());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_limiter_commands_parse() {
        use LimitEdit::{HomeHere, Items, Set, Show};
        let e = |v: &[&str]| limit_edit(&args(v));
        assert_eq!(e(&[]), Ok(Show));
        assert_eq!(e(&["on"]), Ok(Set("action_limiter.enabled", json!(true))));
        assert_eq!(e(&["OFF"]), Ok(Set("action_limiter.enabled", json!(false))));
        for (word, path) in [
            ("movement", "movement"),
            ("inventory", "inventory"),
            ("breaking", "breaking"),
            ("interact", "interact"),
            ("enderchest", "ender_chest"),
            ("useitem", "use_item"),
            ("booksigning", "book_signing"),
            ("chat", "chat"),
            ("servercommands", "server_commands"),
            ("respawn", "respawn"),
        ] {
            let full: &'static str = Box::leak(format!("action_limiter.{path}").into_boxed_str());
            assert_eq!(e(&[word, "off"]), Ok(Set(full, json!(false))), "{word}");
            assert_eq!(e(&[word, "on"]), Ok(Set(full, json!(true))), "{word}");
            assert!(e(&[word, "maybe"]).is_err(), "{word}");
            assert!(e(&[word]).is_err(), "{word}");
        }
        assert_eq!(
            e(&["distance", "64"]),
            Ok(Set("action_limiter.distance", json!(64.0)))
        );
        assert_eq!(
            e(&["distance", "off"]),
            Ok(Set("action_limiter.distance", Value::Null))
        );
        assert!(e(&["distance", "far"]).is_err());
        assert!(e(&["distance", "NaN"]).is_err());
        assert_eq!(
            e(&["miny", "-60"]),
            Ok(Set("action_limiter.min_y", json!(-60.0)))
        );
        assert_eq!(
            e(&["miny", "off"]),
            Ok(Set("action_limiter.min_y", Value::Null))
        );
        assert_eq!(e(&["home", "here"]), Ok(HomeHere));
        assert_eq!(
            e(&["home", "bot"]),
            Ok(Set("action_limiter.home", Value::Null))
        );
        assert_eq!(
            e(&["home", "10", "-20.5"]),
            Ok(Set("action_limiter.home", json!([10.0, -20.5])))
        );
        assert!(e(&["home", "10"]).is_err());
        assert_eq!(e(&["items"]), Ok(Items(ItemsOp::List, String::new())));
        assert_eq!(
            e(&["items", "add", "TNT"]),
            Ok(Items(ItemsOp::Add, "tnt".into()))
        );
        assert_eq!(
            e(&["items", "rm", "tnt"]),
            Ok(Items(ItemsOp::Del, "tnt".into()))
        );
        assert_eq!(
            e(&["items", "clear"]),
            Ok(Items(ItemsOp::Clear, String::new()))
        );
        assert!(e(&["flying", "on"]).is_err());
    }

    #[test]
    fn the_limiter_is_set_by_commands_and_kept() {
        let (state, mut inner, dir) = setup("limiter_cmd", json!({}));
        let run = |inner: &mut crate::Guard<'_>, a: &[&str]| {
            said(limiter_with(&state, inner, &args(a), Some((12.5, -3.5))))
        };
        assert!(run(&mut inner, &[]).contains("action limiter"));
        run(&mut inner, &["distance", "40"]);
        run(&mut inner, &["home", "here"]);
        run(&mut inner, &["items", "add", "Minecraft:TNT"]);
        run(&mut inner, &["items", "add", "ender_pearl"]);
        run(&mut inner, &["chat", "off"]);
        let on = run(&mut inner, &["on"]);
        assert!(on.contains("saved"), "{on}");
        let cfg = state.cfg();
        assert!(cfg.action_limiter.enabled && !cfg.action_limiter.chat);
        assert_eq!(cfg.action_limiter.distance, Some(40.0));
        assert_eq!(cfg.action_limiter.home, Some([12.5, -3.5]));
        assert_eq!(cfg.action_limiter.items, ["tnt", "ender_pearl"]);
        // live in the attach, for the pilot who isn't an owner
        let l = handle(&state).limits(u(ALEX));
        assert!(!l.allow_chat);
        assert_eq!(l.movement_home, Some((12.5, -3.5)));
        assert_eq!(l.items_blacklist, [ItemKind::Tnt, ItemKind::EnderPearl]);
        assert!(handle(&state).limits(u(STEVE)).is_unrestricted());
        assert!(run(&mut inner, &["items", "add", "tnt"]).contains("limited already"));
        assert!(run(&mut inner, &["items", "list"]).contains("tnt, ender_pearl"));
        assert!(run(&mut inner, &["items", "rm", "dirt"]).contains("isn't limited"));
        run(&mut inner, &["items", "rm", "tnt"]);
        assert_eq!(state.cfg().action_limiter.items, ["ender_pearl"]);
        // refused values change nothing
        let bad = run(&mut inner, &["distance", "-3"]);
        assert!(bad.contains("distance"), "{bad}");
        let bad = run(&mut inner, &["items", "add", "not_an_item"]);
        assert!(bad.contains("not an item id"), "{bad}");
        assert_eq!(state.cfg().action_limiter.distance, Some(40.0));
        run(&mut inner, &["distance", "off"]);
        run(&mut inner, &["items", "clear"]);
        assert_eq!(state.cfg().action_limiter.distance, None);
        assert!(state.cfg().action_limiter.items.is_empty());
        assert!(run(&mut inner, &["home", "bot"]).contains("saved"));
        // it is on disk, and the owner-only section can't be set by a pilot
        let back = crate::station::Station::load(&state.cfg().chambers_file).unwrap();
        assert!(crate::settings::get_override(&back.settings, "action_limiter.enabled").is_some());
        let e = crate::settings::plan_set_as(
            &state.base(),
            &inner.station.settings,
            "action_limiter.enabled",
            "off",
            false,
        )
        .err()
        .unwrap();
        assert!(e.contains("owner"), "{e}");
        assert!(
            crate::settings::plan_set_as(
                &state.base(),
                &inner.station.settings,
                "action_limiter.enabled",
                "off",
                true
            )
            .is_ok()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_chat_history_is_set_and_checked() {
        let (state, mut inner, dir) = setup("history", json!({}));
        let run = |inner: &mut crate::Guard<'_>, a: &[&str]| said(history(&state, inner, &args(a)));
        assert!(run(&mut inner, &[]).contains("chat history"));
        assert_eq!(run(&mut inner, &["on"]), "§b[pp] §fsaved");
        run(&mut inner, &["seconds", "120"]);
        run(&mut inner, &["max", "50"]);
        run(&mut inner, &["spectators", "off"]);
        let c = state.cfg().chat_history.clone();
        assert_eq!(
            c,
            ChatHistory {
                enabled: true,
                seconds: 120,
                max: 50,
                spectators: false
            }
        );
        for bad in [
            ["seconds", "0"],
            ["seconds", "4000"],
            ["max", "0"],
            ["max", "5000"],
        ] {
            let e = run(&mut inner, &bad);
            assert!(e.contains("chat_history"), "{bad:?}: {e}");
        }
        assert!(run(&mut inner, &["seconds", "soon"]).contains("use /pp chathistory"));
        assert!(run(&mut inner, &["max"]).contains("use /pp chathistory"));
        assert_eq!(state.cfg().chat_history, c, "refused values change nothing");
        run(&mut inner, &["off"]);
        assert!(!state.cfg().chat_history.enabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn random_offsets_are_far_aligned_and_valid() {
        let low = random_offsets(|r| if *r.end() == 1 { 0 } else { *r.start() });
        assert_eq!(low, (-1_000_000, -1_000_000));
        let high = random_offsets(|r| *r.end());
        assert_eq!(high, (3_500_000, 3_500_000));
        let mut rng = rand::rng();
        for _ in 0..200 {
            let (x, z) = random_offsets(|r| rand::RngExt::random_range(&mut rng, r));
            for v in [x, z] {
                assert_eq!(v % 16, 0);
                assert!((1_000_000..=3_500_000).contains(&v.abs()), "{v}");
            }
            assert!(CoordObf::constant(x, z).is_ok());
        }
    }

    #[test]
    fn the_coordinate_offset_is_checked_stored_and_never_said() {
        let (state, mut inner, dir) = setup("obf", json!({}));
        let run = |inner: &mut crate::Guard<'_>, a: &[&str]| said(coord_obf(&state, inner, &args(a)));
        let r = run(&mut inner, &[]);
        assert!(r.contains("EXPERIMENTAL") && r.contains("off"), "{r}");
        for bad in [
            ["constant", "8", "0"],
            ["constant", "0", "-17"],
            ["constant", "160000000", "0"],
        ] {
            let e = run(&mut inner, &bad);
            assert!(e.contains("offsets must be"), "{bad:?}: {e}");
        }
        assert!(run(&mut inner, &["constant", "x", "0"]).contains("use /pp coordobf"));
        assert_eq!(state.cfg().coord_obf.mode, ObfMode::Off, "refused");
        let r = run(&mut inner, &["constant", "1600", "-320"]);
        assert!(
            r.contains("EXPERIMENTAL") && r.contains("connect after"),
            "{r}"
        );
        assert!(!r.contains("1600") && !r.contains("320"), "{r}");
        let c = state.cfg().coord_obf.clone();
        assert_eq!(
            (c.mode, c.offset_x, c.offset_z),
            (ObfMode::Constant, 1600, -320)
        );
        assert_eq!(c.mode(), CoordObf::constant(1600, -320).unwrap());
        // owners see real coordinates unless asked
        assert!(!c.owners);
        run(&mut inner, &["owners", "on"]);
        assert!(state.cfg().coord_obf.owners);
        // the listing hides the offsets
        let tree = crate::settings::tree(&state.base(), &inner.station.settings, &state.cfg());
        let list = crate::settings::entries(
            &tree,
            &inner.station.settings,
            &state.base().boot,
            "coord_obf",
        )
        .unwrap();
        for e in &list {
            if e.path.contains("offset") {
                assert_eq!(e.value, "hidden", "{}", e.path);
            }
        }
        // a random one is stored and not said
        let r = run(&mut inner, &["random"]);
        let c = state.cfg().coord_obf.clone();
        assert_eq!(c.mode, ObfMode::Constant);
        assert!(c.offset_x != 0 && c.offset_z != 0);
        assert!(
            !r.contains(&c.offset_x.to_string()) && !r.contains(&c.offset_z.to_string()),
            "{r}"
        );
        let back = crate::station::Station::load(&state.cfg().chambers_file).unwrap();
        assert!(crate::settings::get_override(&back.settings, "coord_obf").is_some());
        let r = run(&mut inner, &["off"]);
        assert!(r.contains("off"), "{r}");
        assert_eq!(state.cfg().coord_obf.mode(), CoordObf::Off);
        assert!(run(&mut inner, &["sideways"]).contains("use /pp coordobf"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn spectator_list_is_for_everyone_and_changes_are_for_owners() {
        let (state, mut inner, dir) = setup("spectator_gate", json!({}));
        let pilot_alex = pilot(ALEX, false, false);
        let watcher_bob = pilot(BOB, false, true);
        let owner = pilot(STEVE, true, false);
        for who in [pilot_alex, watcher_bob, owner] {
            let r = spectators(&state, &mut inner, who, &[]);
            assert!(r.contains("spectating"), "{r}");
            assert!(spectators(&state, &mut inner, who, &["list"]).contains("nobody is watching"));
        }
        for a in [
            &["off"][..],
            &["on"],
            &["kick", "Bob"],
            &["whitelist"],
            &["whitelist", "add", "Alex"],
            &["whitelist", "rm", "Bob"],
        ] {
            for who in [pilot_alex, watcher_bob] {
                let r = spectators(&state, &mut inner, who, a);
                assert!(r.contains("only an owner"), "{a:?}: {r}");
            }
        }
        assert!(state.cfg().spectators.enabled);
        assert_eq!(
            inner.spectator_allow,
            [u(BOB)].into(),
            "nothing was written"
        );
        let r = spectators(&state, &mut inner, owner, &["frob"]);
        assert!(r.contains("use /pp spectator"), "{r}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn spectating_is_switched_and_the_watch_list_is_edited() {
        let (state, mut inner, dir) = setup("spectator_edit", json!({}));
        let owner = pilot(STEVE, true, false);
        let h = handle(&state);
        // pilots and the listed watchers may watch
        assert!(h.spectator_allow_list().contains(u(BOB)));
        assert!(h.spectator_allow_list().contains(u(ALEX)));
        assert!(!h.spectator_allow_list().contains(u(99)));
        let r = spectators(
            &state,
            &mut inner,
            owner,
            &["whitelist", "add", &u(99).to_string()],
        );
        assert!(r.contains("may watch"), "{r}");
        assert!(
            spectators(
                &state,
                &mut inner,
                owner,
                &["whitelist", "add", &u(99).to_string()]
            )
            .contains("already")
        );
        assert!(h.spectator_allow_list().contains(u(99)));
        assert!(
            inner
                .station
                .spectator_allow
                .as_ref()
                .unwrap()
                .contains(&u(99))
        );
        let back = crate::station::Station::load(&state.cfg().chambers_file).unwrap();
        assert_eq!(back.spectator_allow, inner.station.spectator_allow);
        let r = spectators(&state, &mut inner, owner, &["whitelist"]);
        assert!(r.contains("Bob") && r.contains(&u(99).to_string()), "{r}");
        let r = spectators(
            &state,
            &mut inner,
            owner,
            &["whitelist", "rm", &u(99).to_string()],
        );
        assert!(r.contains("no longer"), "{r}");
        assert!(
            spectators(&state, &mut inner, owner, &["whitelist", "rm", "Bob"])
                .contains("no longer")
        );
        assert!(!h.spectator_allow_list().contains(u(BOB)));
        assert!(
            spectators(&state, &mut inner, owner, &["whitelist", "rm", "Bob"])
                .contains("not on it")
        );
        assert!(
            spectators(&state, &mut inner, owner, &["whitelist", "add", "nobody"])
                .contains("isn't online")
        );
        // off: nobody may watch, pilots' list included
        assert!(spectators(&state, &mut inner, owner, &["off"]).contains("off"));
        assert!(!state.cfg().spectators.enabled);
        assert!(!h.spectator_allow_list().contains(u(ALEX)));
        assert!(spectators(&state, &mut inner, owner, &["on"]).contains("on"));
        assert!(h.spectator_allow_list().contains(u(ALEX)));
        // kick of someone not watching
        assert!(spectators(&state, &mut inner, owner, &["kick", "Bob"]).contains("isn't watching"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn swap_is_for_the_pilot_and_for_watchers_who_may_drive() {
        let (state, mut inner, dir) = setup("swap", json!({}));
        let h = handle(&state);
        // nobody is attached: a pilot has nothing to give up
        let r = said(swap(&state, &mut inner, pilot(ALEX, false, false), false));
        assert!(r.contains("aren't in control"), "{r}");
        // a watcher who may only watch can't take control
        let r = said(swap(&state, &mut inner, pilot(BOB, false, true), false));
        assert!(r.contains("only watch"), "{r}");
        // with spectating off a pilot can't give up the view
        crate::settings::set_raw(&state, &mut inner, "spectators.enabled", json!(false)).unwrap();
        let r = said(spectate(&state, &mut inner, pilot(ALEX, false, false)));
        assert!(r.contains("spectating is off"), "{r}");
        let r = said(spectate(&state, &mut inner, pilot(ALEX, false, true)));
        assert!(r.contains("watching already"), "{r}");
        // a watcher who may drive asks to; nothing is attached to refuse it
        // (no running bot), so the library says no
        let r = said(swap(&state, &mut inner, pilot(ALEX, false, true), false));
        assert!(r.contains("couldn't take control"), "{r}");
        assert!(inner.guests.swap.is_none());
        assert!(h.attached().is_none());
        let r = said(swap(&state, &mut inner, pilot(ALEX, false, true), true));
        assert!(r.contains("couldn't take control"), "{r}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn playercam_toggles_and_is_kept() {
        let (state, mut inner, dir) = setup("playercam", json!({}));
        assert!(!state.cfg().spectators.follow);
        assert!(said(playercam(&state, &mut inner, None)).contains("follow"));
        assert!(handle(&state).spectator_follow());
        assert!(said(playercam(&state, &mut inner, None)).contains("fly free"));
        assert!(!handle(&state).spectator_follow());
        assert!(said(playercam(&state, &mut inner, Some(false))).contains("fly free"));
        assert!(said(playercam(&state, &mut inner, Some(false))).contains("fly free"));
        assert!(!state.cfg().spectators.follow);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn former_owner_gets_updated_coord_obf() {
        let (state, mut inner, dir) = setup("obf_former", json!({}));
        let h = handle(&state);
        inner.station.owners = Some(vec![u(ALEX), u(BOB)]);
        sync(&state, &mut inner, None, &state.cfg());
        // remove Bob from owners
        inner.station.owners = Some(vec![u(ALEX)]);
        sync(&state, &mut inner, None, &state.cfg());
        // enable coord_obf for non-owners
        crate::settings::set_raw(
            &state,
            &mut inner,
            "coord_obf",
            json!({"mode": "constant", "offset_x": 1600, "offset_z": -320, "owners": false}),
        )
        .unwrap();
        let expected = CoordObf::constant(1600, -320).unwrap();
        assert_eq!(h.port().obf_for(u(BOB)), expected);
        assert_eq!(h.port().obf_for(u(ALEX)), CoordObf::Off);
        // turning off updates Bob too
        crate::settings::set_raw(&state, &mut inner, "coord_obf.mode", json!("off")).unwrap();
        assert_eq!(h.port().obf_for(u(BOB)), CoordObf::Off);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn limiter_items_normalizes_config_prefixed_entries() {
        let (state, mut inner, dir) = setup(
            "limiter_norm",
            json!({"action_limiter": {"items": ["minecraft:TNT"]}}),
        );
        let add = said(limiter_with(
            &state,
            &mut inner,
            &["items".into(), "add".into(), "tnt".into()],
            None,
        ));
        assert!(add.contains("already"), "{add}");
        let rm = said(limiter_with(
            &state,
            &mut inner,
            &["items".into(), "rm".into(), "tnt".into()],
            None,
        ));
        assert!(rm.contains("saved"), "{rm}");
        assert!(state.cfg().action_limiter.items.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn edit_allow_noop_leaves_station_unset_and_watch_clears_stale_swap() {
        let (state, mut inner, dir) = setup("edit_noop", json!({}));
        assert_eq!(edit_allow(&state, &mut inner, u(99), false), Ok(false));
        assert_eq!(inner.station.spectator_allow, None);
        // forced swap for a spectator who is not watching clears immediately
        inner.guests.swap = Some((u(BOB), Instant::now()));
        watch(&state, &mut inner);
        assert!(inner.guests.swap.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
