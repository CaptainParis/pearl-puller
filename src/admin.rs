//! The admin's station changes (from `/pp` while attached): home, who may
//! attach and a reset of the chambers; settings are in [`crate::settings`].
//! Each is kept in `station.json` (see [`crate::station`]): the file is
//! written first, and only a change that was saved is applied.

use azalea::Client;
use uuid::Uuid;

use crate::{Guard, Inner, State, config::HomePos, job::HomeSpot, station, unix_now};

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

/// Where the bot stands, as a home (exact sub-block coordinates).
fn here(bot: &Client) -> Result<station::Home, &'static str> {
    let pos = HomePos::from_vec3(bot.position().map_err(|_| "the bot isn't in a world")?);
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

/// Set home to an exact sub-block position in the bot's current dimension.
pub fn set_home_at(
    bot: &Client,
    state: &State,
    inner: &mut crate::Guard<'_>,
    pos: HomePos,
) -> Result<HomePos, &'static str> {
    if !pos.is_valid() {
        return Err("home must be finite coordinates within the world");
    }
    let dimension = bot
        .world_name()
        .map_err(|_| "the bot isn't in a world")?
        .to_string();
    let home = station::Home { pos, dimension };
    let mut next = inner.station.clone();
    next.home = Some(home.clone());
    commit(state, inner, next)?;
    apply_home(inner, &home);
    let cfg = state.cfg();
    crate::guest::sync(state, inner, Some(&cfg), &cfg);
    println!("home set{}", crate::config::at(home.pos));
    Ok(home.pos)
}

/// Make where the bot stands its home.
pub fn set_home_here(
    bot: &Client,
    state: &State,
    inner: &mut crate::Guard<'_>,
) -> Result<HomePos, &'static str> {
    let home = here(bot)?;
    set_home_at(bot, state, inner, home.pos)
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

/// Write the planned chambers backup with `inner` unlocked while holding `inner.saving`.
fn write_backup_unlocked(
    inner: &mut Guard<'_>,
    now: u64,
) -> Result<Option<std::path::PathBuf>, &'static str> {
    let plan = inner.registry.backup_plan(now).map_err(|e| {
        eprintln!("can't back up the chambers: {e}");
        "couldn't back up the chambers, nothing changed"
    })?;
    let Some((path, bytes)) = plan else {
        return Ok(None);
    };
    inner.saving = true;
    let res = parking_lot::MutexGuard::unlocked(inner, || {
        crate::registry::write_private(&path, &bytes)
    });
    inner.saving = false;
    res.map_err(|e| {
        eprintln!("can't back up the chambers: {e}");
        "couldn't back up the chambers, nothing changed"
    })?;
    Ok(Some(path))
}

fn clear_chambers(state: &State, inner: &mut Inner, backup: Option<std::path::PathBuf>) -> Option<String> {
    let n = inner.registry.chambers.len();
    inner.registry.clear_all();
    inner.known_trapdoors.clear();
    inner.tracker.clear();
    state.pearls.set_live(false);
    let backup = backup.map(|b| b.display().to_string());
    println!(
        "chambers reset: {n} forgotten (backup {})",
        backup.as_deref().unwrap_or("none")
    );
    backup
}

/// Forget every chamber. The backup file's name, if there were any.
pub fn reset_chambers(state: &State, inner: &mut Guard<'_>) -> Result<Option<String>, &'static str> {
    if let Some(why) = reset_blocked(inner) {
        return Err(why);
    }
    let backup = write_backup_unlocked(inner, unix_now())?;
    Ok(clear_chambers(state, inner, backup))
}

/// A new station: base name, home where the bot stands, chambers
/// forgotten. Everything is checked and backed up before station.json is written.
pub fn setup(
    bot: &Client,
    state: &State,
    inner: &mut crate::Guard<'_>,
    name: &str,
) -> Result<(HomePos, Option<String>), &'static str> {
    let home = here(bot)?;
    setup_at(state, inner, name, home)
}

fn setup_at(
    state: &State,
    inner: &mut Guard<'_>,
    name: &str,
    home: station::Home,
) -> Result<(HomePos, Option<String>), &'static str> {
    let name = station::parse_name(name)
        .ok()
        .flatten()
        .ok_or("a base name is 1 to 32 letters, digits, _ or -")?;
    if let Some(why) = reset_blocked(inner) {
        return Err(why);
    }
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
    let backup = write_backup_unlocked(inner, unix_now())?;
    if inner.busy || !inner.queue.is_empty() {
        return Err("pulls are waiting: try again once the queue is empty");
    }
    let mut next = inner.station.clone();
    next.settings = change.over;
    next.home = Some(home.clone());
    commit(state, inner, next)?;
    apply_home(inner, &home);
    crate::settings::apply(state, inner, change.live);
    let backup = clear_chambers(state, inner, backup);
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
    if !changed {
        return Ok(false);
    }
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
    let cfg = state.cfg();
    crate::guest::sync(state, inner, Some(&cfg), &cfg);
    Ok(true)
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

    #[test]
    fn reset_chambers_blocks_when_busy_or_saving_and_backs_up() {
        let (state, mut inner, dir) = state_in("admin_reset", json!({}));
        inner.registry = crate::registry::Registry::load(state.cfg().chambers_file.clone()).unwrap();
        assert_eq!(reset_chambers(&state, &mut inner).unwrap(), None);
        inner.registry.upsert(crate::registry::Chamber {
            pos: azalea::BlockPos::new(0, 64, 0),
            trapdoor: azalea::BlockPos::new(0, 65, 0),
            owner: Uuid::from_u128(1),
            pearl_uuid: Uuid::from_u128(2),
            label: None,
            owner_name: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });
        inner.busy = true;
        assert!(reset_chambers(&state, &mut inner).is_err());
        inner.busy = false;
        inner.saving = true;
        assert!(reset_chambers(&state, &mut inner).is_err());
        inner.saving = false;
        let backup = reset_chambers(&state, &mut inner).unwrap().unwrap();
        assert!(std::path::Path::new(&backup).exists());
        assert!(inner.registry.chambers.is_empty());
        assert!(!inner.saving);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn attach_allow_noop_does_not_write_station_and_keeps_one() {
        let (mut state, mut inner, dir) = state_in("admin_allow", json!({}));
        assert!(attach_allow(&state, &mut inner, Uuid::from_u128(1), true).is_err());
        let handle = azalea_attach::AttachPlugin::new("127.0.0.1:25570".parse().unwrap()).handle();
        state.attach = Some(handle);
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        inner.attach_allow.insert(a);
        assert_eq!(attach_allow(&state, &mut inner, a, true), Ok(false));
        assert_eq!(inner.station.attach_allow, None, "no-op must not freeze");
        assert_eq!(attach_allow(&state, &mut inner, a, false).unwrap_err(), "that would leave nobody able to join");
        assert_eq!(attach_allow(&state, &mut inner, b, true), Ok(true));
        assert_eq!(attach_allow(&state, &mut inner, a, false), Ok(true));
        assert!(inner.attach_allow.contains(&b) && !inner.attach_allow.contains(&a));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn setup_at_updates_base_name_home_and_clears_chambers() {
        let (state, mut inner, dir) = state_in("admin_setup", json!({}));
        let home = station::Home {
            pos: HomePos::new(10.85, 64.5, -19.2),
            dimension: "minecraft:overworld".into(),
        };
        assert!(setup_at(&state, &mut inner, "bad name", home.clone()).is_err());
        let (pos, backup) = setup_at(&state, &mut inner, "base1", home.clone()).unwrap();
        assert_eq!(pos, home.pos);
        assert!(backup.is_none());
        assert_eq!(state.cfg().base_name, "base1");
        assert_eq!(inner.home.as_ref().map(|h| h.pos), Some(home.pos));
        let _ = std::fs::remove_dir_all(dir);
    }
}
