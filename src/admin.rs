//! The admin's station changes (from `/pp` while attached): base name,
//! home, who may attach, kill aura, and a reset of the chambers. Each is
//! kept in `station.json` (see [`crate::station`]): the file is written
//! first, and only a change that was saved is applied.

use azalea::{BlockPos, Client};
use uuid::Uuid;

use crate::{Inner, State, job::HomeSpot, station, unix_now};

/// Save `next` as the station, then make it the bot's.
pub fn commit(
    state: &State,
    inner: &mut Inner,
    next: station::Station,
) -> Result<(), &'static str> {
    next.save(&state.cfg.chambers_file).map_err(|e| {
        eprintln!("can't save station.json: {e}");
        "couldn't save the change, nothing changed"
    })?;
    inner.station = next;
    Ok(())
}

/// Where the bot stands, as a home.
fn here(bot: &Client) -> Result<station::Home, &'static str> {
    let pos = BlockPos::from(bot.position().map_err(|_| "the bot isn't in a world")?);
    let dimension = bot
        .world_name()
        .map_err(|_| "the bot isn't in a world")?
        .to_string();
    Ok(station::Home { pos, dimension })
}

fn apply_home(inner: &mut Inner, home: &station::Home) {
    inner.home = Some(HomeSpot {
        pos: home.pos,
        dimension: home.dimension.clone(),
    });
}

/// Make where the bot stands its home.
pub fn set_home_here(
    bot: &Client,
    state: &State,
    inner: &mut Inner,
) -> Result<BlockPos, &'static str> {
    let home = here(bot)?;
    let mut next = inner.station.clone();
    next.home = Some(home.clone());
    commit(state, inner, next)?;
    apply_home(inner, &home);
    println!("home set to {}", home.pos);
    Ok(home.pos)
}

/// Why the chambers can't be reset now, if they can't: a pull would be
/// for a chamber that's gone, and a save under way would write them back.
fn reset_blocked(inner: &Inner) -> Option<&'static str> {
    if inner.busy || !inner.queue.is_empty() {
        return Some("pulls are waiting: try again once the queue is empty");
    }
    inner
        .saving
        .then_some("the chambers are being saved: try again in a moment")
}

/// Forget every chamber. The backup file's name, if there were any.
pub fn reset_chambers(state: &State, inner: &mut Inner) -> Result<Option<String>, &'static str> {
    if let Some(why) = reset_blocked(inner) {
        return Err(why);
    }
    let n = inner.registry.chambers.len();
    let backup = inner.registry.reset(unix_now()).map_err(|e| {
        eprintln!("can't back up the chambers: {e}");
        "couldn't back up the chambers, nothing changed"
    })?;
    inner.known_trapdoors.clear();
    inner.tracker.clear();
    state.pearls.set_live(false);
    let backup = backup.map(|b| b.display().to_string());
    println!(
        "chambers reset: {n} forgotten (backup {})",
        backup.as_deref().unwrap_or("none")
    );
    Ok(backup)
}

/// A new station: base name, home where the bot stands, chambers
/// forgotten. Everything is checked and saved before anything is wiped.
pub fn setup(
    bot: &Client,
    state: &State,
    inner: &mut Inner,
    name: &str,
) -> Result<(BlockPos, Option<String>), &'static str> {
    let name = station::parse_name(name)
        .ok()
        .flatten()
        .ok_or("a base name is 1 to 32 letters, digits, _ or -")?;
    if let Some(why) = reset_blocked(inner) {
        return Err(why);
    }
    let home = here(bot)?;
    let mut next = inner.station.clone();
    next.base_name = Some(name.clone());
    next.home = Some(home.clone());
    commit(state, inner, next)?;
    inner.base_name = Some(name);
    apply_home(inner, &home);
    let backup = reset_chambers(state, inner)?;
    Ok((home.pos, backup))
}

/// Let a player attach to the bot, or stop letting them (one attached
/// now is detached within seconds). `true` if it changed anything.
pub fn attach_allow(
    state: &State,
    inner: &mut Inner,
    player: Uuid,
    add: bool,
) -> Result<bool, &'static str> {
    let Some(handle) = &state.attach else {
        return Err("attaching is off in the config");
    };
    let mut players = inner.attach_allow.clone();
    let changed = if add {
        players.insert(player)
    } else {
        players.remove(&player)
    };
    if players.is_empty() {
        return Err("that would leave nobody able to join");
    }
    let mut next = inner.station.clone();
    next.attach_allow = Some(players.clone());
    commit(state, inner, next)?;
    handle.set_allow(players.iter().copied());
    println!(
        "attach list: {} {player}",
        if add { "added" } else { "removed" }
    );
    inner.attach_allow = players;
    Ok(changed)
}

/// Kill aura changes: `on`, `off`, `range <blocks>`, `mobs <id,...>`.
pub fn killaura(state: &State, inner: &mut Inner, args: &[String]) -> Result<(), String> {
    let mut next = inner.station.clone();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["on"] => next.killaura = Some(true),
        ["off"] => next.killaura = Some(false),
        ["tps", on @ ("on" | "off")] => next.killaura_tps = Some(*on == "on"),
        ["range", r] => {
            next.killaura_range = Some(r.parse().map_err(|_| "range is a number of blocks")?);
        }
        ["mobs", list @ ..] => {
            let mobs: Vec<String> = list
                .join(",")
                .split(',')
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty())
                .collect();
            if mobs.is_empty() {
                return Err("name the mobs: mobs zombie,hostile".into());
            }
            next.killaura_mobs = Some(mobs);
        }
        _ => return Err("use on, off, range <blocks>, mobs <id,...> or tps on|off".into()),
    }
    // checked before it is kept: a bad range or mob id changes nothing
    let mut k = state.cfg.auto_kill.clone();
    k.enabled = next.killaura.unwrap_or(k.enabled);
    k.range = next.killaura_range.unwrap_or(k.range);
    if let Some(m) = &next.killaura_mobs {
        k.mobs.clone_from(m);
    }
    k.tps_adapt = next.killaura_tps.unwrap_or(k.tps_adapt);
    k.check()?;
    commit(state, inner, next).map_err(str::to_owned)?;
    inner.auto_kill = k;
    // a mob aimed at may not be a target any more
    inner.attack = Default::default();
    Ok(())
}

/// A player by tab-list name or UUID.
pub fn player(bot: &Client, inner: &Inner, word: &str) -> Option<Uuid> {
    word.parse().ok().or_else(|| {
        bot.player_uuid_by_username(word)
            .ok()
            .flatten()
            .or_else(|| inner.known_names.get(&word.to_ascii_lowercase()).copied())
    })
}
