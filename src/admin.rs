//! The admin's station changes (from `/pp` while attached): base name,
//! home, whitelist, kill aura, and a reset of the chambers. Each is kept
//! in `station.json` (see [`crate::station`]).

use azalea::{BlockPos, Client};
use uuid::Uuid;

use crate::{Inner, State, job::HomeSpot, registry, save_station, station};

/// Make where the bot stands its home.
pub fn set_home_here(
    bot: &Client,
    state: &State,
    inner: &mut Inner,
) -> Result<BlockPos, &'static str> {
    let pos = BlockPos::from(bot.position().map_err(|_| "the bot isn't in a world")?);
    let dimension = bot.world_name().map_or_else(
        |_| registry::DEFAULT_DIMENSION.to_owned(),
        |w| w.to_string(),
    );
    inner.station.home = Some(station::Home {
        pos,
        dimension: dimension.clone(),
    });
    save_station(state, inner)?;
    inner.home = Some(HomeSpot { pos, dimension });
    println!("home set to {pos}");
    Ok(pos)
}

/// Forget every chamber (a backup of the file is kept). Not while a pull
/// waits or runs: it would be for a chamber that's gone.
pub fn reset_chambers(inner: &mut Inner) -> Result<usize, &'static str> {
    if inner.busy || !inner.queue.is_empty() {
        return Err("pulls are waiting: try again once the queue is empty");
    }
    let n = inner.registry.chambers.len();
    inner.registry.reset().map_err(|e| {
        eprintln!("can't back up the chambers file: {e}");
        "couldn't back up the chambers file, nothing changed"
    })?;
    inner.known_trapdoors.clear();
    inner.tracker.clear();
    println!("chambers reset: {n} forgotten (backup in chambers.json.bak)");
    Ok(n)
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
    inner.station.attach_allow = Some(players.clone());
    save_station(state, inner)?;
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
        ["mobs", list @ ..] if !list.is_empty() => {
            next.killaura_mobs = Some(
                list.join(",")
                    .split(',')
                    .map(|m| m.trim().to_owned())
                    .filter(|m| !m.is_empty())
                    .collect(),
            );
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
    inner.station = next;
    save_station(state, inner).map_err(str::to_owned)?;
    inner.auto_kill = k;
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
