//! Owners: the pilots who may also change what only config.json could
//! (the locked settings, secrets, webhooks) and restart the bot. They are
//! kept in `station.json` (`owners`, in order).
//!
//! While `owners` is unset, the owner is the first `attach.allow` entry of
//! config.json, if that player may still attach, and nobody else can become
//! one. Only with no `attach.allow` at all does the first player allowed to
//! attach who attaches become the owner. Either way it
//! is stored the first time that player attaches, so a later change of
//! config.json's list doesn't hand the bot to someone else.

use std::collections::HashSet;

use uuid::Uuid;

use crate::{config::Config, station::Station};

/// Most owners.
pub const MAX_OWNERS: usize = 8;

/// The owner an unset `owners` means: config.json's first `attach.allow`
/// entry, if it may attach.
pub fn default_owner(cfg: &Config, allow: &HashSet<Uuid>) -> Option<Uuid> {
    cfg.attach
        .as_ref()?
        .allow
        .first()
        .copied()
        .filter(|u| allow.contains(u))
}

/// The owners now, as stored or by the default.
pub fn owners(station: &Station, cfg: &Config, allow: &HashSet<Uuid>) -> Vec<Uuid> {
    match &station.owners {
        Some(list) => list.clone(),
        None => default_owner(cfg, allow).into_iter().collect(),
    }
}

pub fn is_owner(station: &Station, cfg: &Config, allow: &HashSet<Uuid>, who: Uuid) -> bool {
    owners(station, cfg, allow).contains(&who)
}

/// The owners to store when `pilot` attaches, if that is to be written: no
/// list is stored yet and the pilot is (or, with no default, becomes) the
/// owner.
pub fn claim(
    station: &Station,
    cfg: &Config,
    allow: &HashSet<Uuid>,
    pilot: Uuid,
) -> Option<Vec<Uuid>> {
    if station.owners.is_some() || !allow.contains(&pilot) {
        return None;
    }
    let first = cfg.attach.as_ref().and_then(|a| a.allow.first().copied());
    match first {
        // a list names who: nobody else takes the bot, whatever it became
        Some(owner) => (owner == pilot).then(|| vec![pilot]),
        None => Some(vec![pilot]),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// That would leave nobody.
    Last,
    Full,
}

impl Refused {
    pub fn text(&self) -> String {
        match self {
            Self::Last => "that is the last owner: add another first".to_owned(),
            Self::Full => format!("at most {MAX_OWNERS} owners"),
        }
    }
}

/// `owners` with `who` added; `None` if they are one already.
pub fn added(owners: &[Uuid], who: Uuid) -> Result<Option<Vec<Uuid>>, Refused> {
    if owners.contains(&who) {
        return Ok(None);
    }
    if owners.len() >= MAX_OWNERS {
        return Err(Refused::Full);
    }
    let mut out = owners.to_vec();
    out.push(who);
    Ok(Some(out))
}

/// `owners` without `who`; `None` if they aren't one. The last owner can't
/// go.
pub fn removed(owners: &[Uuid], who: Uuid) -> Result<Option<Vec<Uuid>>, Refused> {
    if !owners.contains(&who) {
        return Ok(None);
    }
    if owners.len() == 1 {
        return Err(Refused::Last);
    }
    Ok(Some(owners.iter().copied().filter(|u| *u != who).collect()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn u(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn cfg(allow: &[u128]) -> Config {
        let list: Vec<String> = allow.iter().map(|n| u(*n).to_string()).collect();
        Config::parse(&json!({"attach": {"bind": "127.0.0.1:25570", "allow": list}}).to_string())
            .unwrap()
    }

    fn allow(v: &[u128]) -> HashSet<Uuid> {
        v.iter().map(|n| u(*n)).collect()
    }

    #[test]
    fn the_first_allowed_entry_owns_the_bot_until_owners_are_stored() {
        let c = cfg(&[5, 6]);
        let st = Station::default();
        assert_eq!(owners(&st, &c, &allow(&[5, 6])), [u(5)]);
        assert!(is_owner(&st, &c, &allow(&[5, 6]), u(5)));
        assert!(
            !is_owner(&st, &c, &allow(&[5, 6]), u(6)),
            "a pilot, not an owner"
        );
        // the first entry was taken off the attach list: nobody by default
        assert!(owners(&st, &c, &allow(&[6])).is_empty());
        // no attach, or an empty list
        assert!(owners(&st, &Config::default(), &allow(&[5])).is_empty());
        assert!(owners(&st, &cfg(&[]), &allow(&[5])).is_empty());
        // stored owners win over the default
        let st = Station {
            owners: Some(vec![u(6)]),
            ..Station::default()
        };
        assert_eq!(owners(&st, &c, &allow(&[5, 6])), [u(6)]);
    }

    #[test]
    fn the_owner_is_stored_when_that_player_first_attaches() {
        let c = cfg(&[5, 6]);
        let st = Station::default();
        let a = allow(&[5, 6]);
        assert_eq!(claim(&st, &c, &a, u(5)), Some(vec![u(5)]));
        assert_eq!(claim(&st, &c, &a, u(6)), None, "not the first entry");
        assert_eq!(claim(&st, &c, &a, u(9)), None, "can't attach at all");
        // with no first entry the first pilot who may attach takes it
        let none = cfg(&[]);
        let a2 = allow(&[7, 8]);
        assert_eq!(claim(&st, &none, &a2, u(8)), Some(vec![u(8)]));
        assert_eq!(claim(&st, &none, &a2, u(9)), None);
        // already stored: nothing to write
        let stored = Station {
            owners: Some(vec![u(5)]),
            ..Station::default()
        };
        assert_eq!(claim(&stored, &c, &a, u(5)), None);
        // the attach list in station.json (a set) doesn't change the rule
        let listed = Station {
            attach_allow: Some(allow(&[6, 5])),
            ..Station::default()
        };
        assert_eq!(owners(&listed, &c, &a), [u(5)]);
        assert_eq!(claim(&listed, &c, &a, u(6)), None);
    }

    #[test]
    fn the_last_owner_stays() {
        assert_eq!(removed(&[u(1)], u(1)), Err(Refused::Last));
        assert_eq!(removed(&[u(1), u(2)], u(1)), Ok(Some(vec![u(2)])));
        assert_eq!(removed(&[u(1), u(2)], u(3)), Ok(None), "not an owner");
        assert_eq!(added(&[u(1)], u(2)), Ok(Some(vec![u(1), u(2)])));
        assert_eq!(added(&[u(1)], u(1)), Ok(None));
        let full: Vec<Uuid> = (0..MAX_OWNERS as u128).map(u).collect();
        assert_eq!(added(&full, u(99)), Err(Refused::Full));
        assert!(Refused::Last.text().contains("last owner"));
    }

    #[test]
    fn owners_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("pp_owner_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let chambers = dir.join("chambers.json");
        let st = Station {
            owners: Some(vec![u(5), u(6)]),
            ..Station::default()
        };
        st.save(&chambers).unwrap();
        assert_eq!(
            Station::load(&chambers).unwrap().owners,
            Some(vec![u(5), u(6)])
        );
        // unset stays unset (and isn't written)
        Station::default().save(&chambers).unwrap();
        let text = std::fs::read_to_string(crate::station::file(&chambers)).unwrap();
        assert!(!text.contains("owners"), "{text}");
        assert_eq!(Station::load(&chambers).unwrap().owners, None);
    }

    #[test]
    fn nobody_but_the_first_listed_becomes_the_bootstrap_owner() {
        let c = cfg(&[5, 6]);
        let st = Station::default();
        // the first entry was taken off the attach list (a pilot did, or an
        // old whitelist): the second attacher must not become the owner
        let without_first = allow(&[6]);
        assert_eq!(claim(&st, &c, &without_first, u(6)), None);
        assert_eq!(claim(&st, &c, &without_first, u(5)), None, "can't attach");
        // the first entry once on the list again: it can
        assert_eq!(claim(&st, &c, &allow(&[5, 6]), u(5)), Some(vec![u(5)]));
        // an attach list from station.json with nobody from config.json
        let none = cfg(&[]);
        assert_eq!(claim(&st, &none, &allow(&[7, 8]), u(7)), Some(vec![u(7)]));
        assert_eq!(
            claim(&st, &none, &allow(&[7, 8]), u(9)),
            None,
            "not allowed"
        );
        assert_eq!(
            claim(&st, &Config::default(), &allow(&[7]), u(7)),
            Some(vec![u(7)])
        );
        assert_eq!(claim(&st, &Config::default(), &allow(&[]), u(7)), None);
    }
}
