//! The admin's station changes (from `/pp` while attached): home, who may
//! attach and a reset of the chambers; settings are in [`crate::settings`].
//! Each is kept in `station.json` (see [`crate::station`]): the file is
//! written first, and only a change that was saved is applied.

use azalea::{BlockPos, Client};
use uuid::Uuid;

use crate::{Guard, Inner, State, job::HomeSpot, station, unix_now};

/// Save `next` as the station, then make it the bot's. The file is
/// written with `inner` unlocked (a sync to disk can take long), so another
/// change that comes in meanwhile is refused: the changes are made one at a
/// time, and `next` is made from the station as it is now.
pub fn commit(
    state: &State,
    inner: &mut Guard<'_>,
    next: station::Station,
) -> Result<(), &'static str> {
    const FAILED: &str = "couldn't save the change, nothing changed";
    let Some(_one_at_a_time) = state.station_tx.try_lock() else {
        return Err("another change is being saved: try again in a moment");
    };
    let bytes = next.to_bytes().map_err(|e| {
        eprintln!("can't save station.json: {e}");
        FAILED
    })?;
    let path = station::file(&state.cfg().chambers_file);
    parking_lot::MutexGuard::unlocked(inner, || crate::registry::write_private(&path, &bytes))
        .map_err(|e| {
            eprintln!("can't save station.json: {e}");
            FAILED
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
    inner: &mut crate::Guard<'_>,
) -> Result<BlockPos, &'static str> {
    let home = here(bot)?;
    let mut next = inner.station.clone();
    next.home = Some(home.clone());
    commit(state, inner, next)?;
    apply_home(inner, &home);
    println!("home set{}", crate::config::at(home.pos));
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
    inner: &mut crate::Guard<'_>,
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
    let change = crate::settings::plan_value(
        &state.base(),
        &inner.station.settings,
        "base_name",
        serde_json::Value::String(name),
    )
    .map_err(|e| {
        eprintln!("can't set the base name: {e}");
        "couldn't set the base name, nothing changed"
    })?;
    let mut next = inner.station.clone();
    next.settings = change.over;
    next.home = Some(home.clone());
    commit(state, inner, next)?;
    crate::settings::apply(state, inner, change.live);
    apply_home(inner, &home);
    let backup = reset_chambers(state, inner)?;
    Ok((home.pos, backup))
}

/// Let a player attach to the bot, or stop letting them (one attached
/// now is detached within seconds). `true` if it changed anything.
pub fn attach_allow(
    state: &State,
    inner: &mut crate::Guard<'_>,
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
    crate::guest::sync_allow(state, inner, &state.cfg());
    Ok(changed)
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::settings::tests::state_in;

    fn next(inner: &Inner) -> station::Station {
        let mut next = inner.station.clone();
        next.attach_allow = Some([Uuid::from_u128(7)].into());
        next
    }

    #[test]
    fn a_saved_change_is_applied_and_on_disk() {
        let (state, mut inner, dir) = state_in("admin_commit", json!({}));
        let n = next(&inner);
        commit(&state, &mut inner, n.clone()).unwrap();
        assert_eq!(inner.station, n);
        let saved = station::Station::load(&state.cfg().chambers_file).unwrap();
        assert_eq!(saved.attach_allow, n.attach_allow);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_change_that_could_not_be_saved_is_not_applied() {
        let (state, mut inner, dir) = state_in("admin_commit_fail", json!({}));
        // a folder where the file goes: the rename fails
        let file = station::file(&state.cfg().chambers_file);
        std::fs::create_dir_all(&file).unwrap();
        let n = next(&inner);
        assert!(commit(&state, &mut inner, n).is_err());
        assert_eq!(inner.station, station::Station::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_change_made_while_another_is_written_is_refused() {
        let (state, mut inner, dir) = state_in("admin_commit_busy", json!({}));
        let n = next(&inner);
        let _writing = state.station_tx.lock();
        let e = commit(&state, &mut inner, n).unwrap_err();
        assert!(e.contains("another change"), "{e}");
        assert_eq!(inner.station, station::Station::default());
        let _ = std::fs::remove_dir_all(dir);
    }
}
