//! Visual range alerts: who is near the bot. A player entity that appears
//! is an enter, one that is removed a leave. The tracker is fed by the
//! packet task (see `on_packet` in main.rs) and holds no clock of its own.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Players tracked at most; a server that spawns more is ignored.
const MAX_TRACKED: usize = 512;
/// Cooldown stamps kept at most, the oldest dropped first.
const MAX_STAMPS: usize = 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct VisualRange {
    /// Off by default.
    pub enabled: bool,
    /// Alert when a player comes into range.
    pub enter: bool,
    /// Alert when a player leaves range.
    pub leave: bool,
    /// Players never alerted about: names or UUIDs.
    pub ignore: Vec<String>,
    /// Also skip everyone who owns a chamber, so people pulling don't spam.
    pub ignore_chamber_owners: bool,
    /// Seconds before the same player is alerted about again.
    pub cooldown_s: u64,
}

impl Default for VisualRange {
    fn default() -> Self {
        Self {
            enabled: false,
            enter: true,
            leave: true,
            ignore: Vec::new(),
            ignore_chamber_owners: true,
            cooldown_s: 60,
        }
    }
}

/// A UUID or a player name (1 to 16 letters, digits or `_`).
pub fn valid_entry(s: &str) -> bool {
    s.parse::<Uuid>().is_ok()
        || (!s.is_empty()
            && s.len() <= 16
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

impl VisualRange {
    pub fn check(&self, max_seconds: u64) -> Result<(), String> {
        crate::watch::check_names("visual_range.ignore", &self.ignore)?;
        if self.cooldown_s > max_seconds {
            return Err(format!(
                "visual_range.cooldown_s must be at most {max_seconds} (a day)"
            ));
        }
        Ok(())
    }

    /// Whether `ignore` lists this player by UUID or name.
    #[cfg(test)]
    pub fn listed(&self, uuid: Uuid, name: &str) -> bool {
        listed(&self.ignore, uuid, name)
    }
}

/// Whether two list entries are the same: UUIDs in any format by value,
/// names without regard to case.
pub fn same_entry(a: &str, b: &str) -> bool {
    match (
        (a.len() >= 32).then(|| a.parse::<Uuid>().ok()).flatten(),
        (b.len() >= 32).then(|| b.parse::<Uuid>().ok()).flatten(),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => a.eq_ignore_ascii_case(b),
    }
}

/// Whether `list` (names or UUIDs) has this player.
pub fn listed(list: &[String], uuid: Uuid, name: &str) -> bool {
    list.iter().any(|e| {
        if e.len() >= 32
            && let Ok(u) = e.parse::<Uuid>()
        {
            u == uuid
        } else {
            e.eq_ignore_ascii_case(name)
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Alert {
    Entered(Uuid, String),
    Left(Uuid, String),
}

struct Present {
    id: i32,
    name: String,
    /// The enter passed the ignore list and the cooldown, so the leave is
    /// told too.
    announced: bool,
    /// Seen being pulled (or owning a chamber) while in range.
    puller: bool,
}

#[derive(Default)]
pub struct Range {
    present: HashMap<Uuid, Present>,
    by_id: HashMap<i32, Uuid>,
    /// When each player was last announced. Kept across world changes.
    stamps: HashMap<Uuid, Instant>,
}

impl Range {
    pub fn is_empty(&self) -> bool {
        self.present.is_empty()
    }

    /// A new world or a lost connection: everyone is gone, nothing is told.
    /// Those announced count as seen now, so being back in range soon
    /// (the same player after a reconnect) is no new enter.
    pub fn clear(&mut self, now: Instant) {
        let announced: Vec<Uuid> = self
            .present
            .drain()
            .filter(|(_, p)| p.announced)
            .map(|(uuid, _)| uuid)
            .collect();
        for uuid in announced {
            self.stamp(uuid, now, None);
        }
        self.by_id.clear();
    }

    /// `uuid` was announced at `now`. At the cap, old stamps go first (those
    /// past `cooldown` if it is known, else the oldest).
    fn stamp(&mut self, uuid: Uuid, now: Instant, cooldown: Option<Duration>) {
        if !self.stamps.contains_key(&uuid) && self.stamps.len() >= MAX_STAMPS {
            if let Some(cooldown) = cooldown {
                self.stamps
                    .retain(|_, t| now.saturating_duration_since(*t) < cooldown);
            }
            while self.stamps.len() >= MAX_STAMPS {
                let Some(oldest) = self.stamps.iter().min_by_key(|(_, t)| **t).map(|(u, _)| *u)
                else {
                    break;
                };
                self.stamps.remove(&oldest);
            }
        }
        self.stamps.insert(uuid, now);
    }

    /// Mark present players matching `f` as pullers in place (no allocation).
    pub fn mark_pullers(&mut self, mut f: impl FnMut(Uuid) -> bool) {
        for (&uuid, p) in &mut self.present {
            if !p.puller && f(uuid) {
                p.puller = true;
            }
        }
    }

    #[cfg(test)]
    pub fn mark_puller(&mut self, uuid: Uuid) {
        self.mark_pullers(|u| u == uuid);
    }

    pub fn is_puller(&self, uuid: Uuid) -> bool {
        self.present.get(&uuid).is_some_and(|p| p.puller)
    }

    /// A player already in range when tracking began: listed, and told
    /// when they leave (unless `ignored`), but no enter is told.
    pub fn seed(&mut self, (id, uuid, name): (i32, Uuid, &str), ignored: bool, now: Instant) {
        if let Some(p) = self.present.get_mut(&uuid) {
            self.by_id.remove(&p.id);
            p.id = id;
            p.announced = !ignored;
        } else if self.present.len() < MAX_TRACKED {
            self.present.insert(
                uuid,
                Present {
                    id,
                    name: name.to_owned(),
                    announced: !ignored,
                    puller: false,
                },
            );
        } else {
            return;
        }
        self.take_id(id, uuid);
        if !ignored {
            self.stamp(uuid, now, None);
        }
    }

    /// Everyone in range, as UUID and name.
    pub fn players(&self) -> impl Iterator<Item = (Uuid, &str)> {
        self.present.iter().map(|(u, p)| (*u, p.name.as_str()))
    }

    /// Names of everyone in range, sorted.
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.present.values().map(|p| p.name.clone()).collect();
        v.sort_by_key(|n| n.to_lowercase());
        v
    }

    /// A player entity appeared. `ignored`: the caller's verdict on the
    /// ignore list and chamber owners.
    pub fn add(
        &mut self,
        (id, uuid, name): (i32, Uuid, &str),
        ignored: bool,
        cfg: &VisualRange,
        now: Instant,
    ) -> Option<Alert> {
        if let Some(p) = self.present.get_mut(&uuid) {
            // the same player under a new entity id
            self.by_id.remove(&p.id);
            p.id = id;
            self.take_id(id, uuid);
            return None;
        }
        if self.present.len() >= MAX_TRACKED {
            return None;
        }
        let cooldown = Duration::from_secs(cfg.cooldown_s);
        let quiet = self
            .stamps
            .get(&uuid)
            .is_some_and(|t| now.saturating_duration_since(*t) < cooldown);
        let announced = !ignored && !quiet;
        if announced {
            self.stamp(uuid, now, Some(cooldown));
        }
        self.present.insert(
            uuid,
            Present {
                id,
                name: name.to_owned(),
                announced,
                puller: false,
            },
        );
        self.take_id(id, uuid);
        (announced && cfg.enter).then(|| Alert::Entered(uuid, name.to_owned()))
    }

    /// `id` is `uuid`'s now. Whoever had it before (the server reused it
    /// with no removal) is gone, silently.
    fn take_id(&mut self, id: i32, uuid: Uuid) {
        if let Some(old) = self.by_id.insert(id, uuid)
            && old != uuid
        {
            self.present.remove(&old);
        }
    }

    /// An entity was removed.
    pub fn remove(&mut self, id: i32, cfg: &VisualRange) -> Option<Alert> {
        let uuid = self.by_id.remove(&id)?;
        let p = self.present.remove(&uuid)?;
        (p.announced && cfg.leave).then_some(Alert::Left(uuid, p.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> VisualRange {
        VisualRange {
            enabled: true,
            ..Default::default()
        }
    }

    fn u(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn a_puller_stays_known_while_in_range() {
        let (mut r, c, t) = (Range::default(), cfg(), Instant::now());
        r.add((1, u(1), "Ann"), false, &c, t);
        assert!(!r.is_puller(u(1)));
        r.mark_puller(u(1));
        r.mark_puller(u(9));
        assert!(r.is_puller(u(1)));
        assert!(!r.is_puller(u(9)), "not in range");
        r.remove(1, &c);
        r.add((2, u(1), "Ann"), false, &c, t);
        assert!(!r.is_puller(u(1)), "gone and back: new");
    }

    #[test]
    fn seed_and_clear_keep_the_stamps_capped() {
        let (mut r, t) = (Range::default(), Instant::now());
        for i in 0..(MAX_STAMPS as u128 + 50) {
            let at = t + Duration::from_millis(i as u64);
            r.seed((i as i32, u(i), "X"), false, at);
            r.clear(at);
        }
        assert_eq!(r.stamps.len(), MAX_STAMPS);
        assert!(!r.stamps.contains_key(&u(0)), "the oldest went");
    }

    #[test]
    fn enter_and_leave() {
        let (mut r, c, t) = (Range::default(), cfg(), Instant::now());
        assert_eq!(
            r.add((1, u(1), "Ann"), false, &c, t),
            Some(Alert::Entered(u(1), "Ann".into()))
        );
        assert_eq!(r.names(), ["Ann"]);
        assert_eq!(r.remove(1, &c), Some(Alert::Left(u(1), "Ann".into())));
        assert!(r.is_empty());
        assert_eq!(r.remove(1, &c), None, "already gone");
        assert_eq!(r.remove(9, &c), None, "never seen");
    }

    #[test]
    fn switches_silence_one_side() {
        let (mut r, t) = (Range::default(), Instant::now());
        let c = VisualRange {
            enter: false,
            ..cfg()
        };
        assert_eq!(r.add((1, u(1), "Ann"), false, &c, t), None);
        assert!(r.remove(1, &c).is_some(), "leave still told");
        let c = VisualRange {
            leave: false,
            ..cfg()
        };
        assert!(r.add((2, u(2), "Bob"), false, &c, t).is_some());
        assert_eq!(r.remove(2, &c), None);
    }

    #[test]
    fn ignored_players_are_never_told() {
        let (mut r, c, t) = (Range::default(), cfg(), Instant::now());
        assert_eq!(r.add((1, u(1), "Ann"), true, &c, t), None);
        assert_eq!(r.names(), ["Ann"], "still listed");
        assert_eq!(r.remove(1, &c), None);
    }

    #[test]
    fn a_flickering_player_is_told_once_per_cooldown() {
        let (mut r, c, t) = (Range::default(), cfg(), Instant::now());
        let at = |s| t + Duration::from_secs(s);
        assert!(r.add((1, u(1), "Ann"), false, &c, at(0)).is_some());
        assert!(r.remove(1, &c).is_some());
        assert_eq!(r.add((2, u(1), "Ann"), false, &c, at(5)), None);
        assert_eq!(r.remove(2, &c), None, "no leave without its enter");
        assert!(r.add((3, u(1), "Ann"), false, &c, at(61)).is_some());
        assert!(r.remove(3, &c).is_some());
    }

    #[test]
    fn a_world_change_tells_nothing_and_a_reconnect_does_not_repeat() {
        let (mut r, c, t) = (Range::default(), cfg(), Instant::now());
        assert!(r.add((1, u(1), "Ann"), false, &c, t).is_some());
        r.clear(t);
        assert!(r.is_empty());
        assert_eq!(r.remove(1, &c), None, "no leave for a cleared world");
        let soon = t + Duration::from_secs(10);
        assert_eq!(r.add((7, u(1), "Ann"), false, &c, soon), None);
        let later = t + Duration::from_secs(100);
        r.clear(soon);
        assert!(r.add((7, u(1), "Ann"), false, &c, later).is_some());
    }

    #[test]
    fn a_reconnect_soon_after_a_long_stay_does_not_repeat() {
        let (mut r, c, t) = (Range::default(), cfg(), Instant::now());
        let at = |s| t + Duration::from_secs(s);
        assert!(r.add((1, u(1), "Ann"), false, &c, at(0)).is_some());
        // Ann stood there for five minutes, then the connection dropped
        r.clear(at(300));
        assert_eq!(r.add((9, u(1), "Ann"), false, &c, at(305)), None);
        assert_eq!(r.remove(9, &c), None, "and no leave without an enter");
        // an ignored player's stamp is not made up
        assert_eq!(r.add((2, u(2), "Bob"), true, &c, at(310)), None);
        r.clear(at(311));
        assert!(r.add((2, u(2), "Bob"), false, &c, at(312)).is_some());
    }

    #[test]
    fn players_in_range_when_tracking_began_are_listed_and_left_told() {
        let (mut r, c, t) = (Range::default(), cfg(), Instant::now());
        r.seed((1, u(1), "Ann"), false, t);
        r.seed((2, u(2), "Bob"), true, t);
        assert_eq!(r.names(), ["Ann", "Bob"]);
        assert_eq!(r.remove(1, &c), Some(Alert::Left(u(1), "Ann".into())));
        assert_eq!(r.remove(2, &c), None, "ignored");
        // no enter for Ann again soon: she was told about by the seed
        assert_eq!(r.add((3, u(1), "Ann"), false, &c, t), None);
        // seeding what is tracked already (for the autolog) sets its verdict
        r.add((4, u(4), "Cy"), true, &c, t);
        r.seed((4, u(4), "Cy"), false, t);
        assert_eq!(r.remove(4, &c), Some(Alert::Left(u(4), "Cy".into())));
    }

    #[test]
    fn a_reused_entity_id_drops_the_player_that_had_it() {
        let (mut r, c, t) = (Range::default(), cfg(), Instant::now());
        assert!(r.add((1, u(1), "Ann"), false, &c, t).is_some());
        assert!(r.add((1, u(2), "Bob"), false, &c, t).is_some());
        assert_eq!(r.names(), ["Bob"], "Ann has no ghost");
        assert_eq!(r.remove(1, &c), Some(Alert::Left(u(2), "Bob".into())));
        assert!(r.is_empty());
    }

    #[test]
    fn a_full_stamp_table_forgets_the_oldest_one_only() {
        let (mut r, t) = (Range::default(), Instant::now());
        let c = VisualRange {
            cooldown_s: 86_400,
            ..cfg()
        };
        let at = |s| t + Duration::from_secs(s);
        for n in 0..MAX_STAMPS as u128 {
            r.add((n as i32, u(n + 1), "x"), false, &c, at(n as u64));
            r.remove(n as i32, &c);
        }
        assert_eq!(r.stamps.len(), MAX_STAMPS);
        let late = at(5000);
        assert!(r.add((0, u(9999), "New"), false, &c, late).is_some());
        assert_eq!(r.stamps.len(), MAX_STAMPS);
        assert!(!r.stamps.contains_key(&u(1)), "the oldest went");
        assert!(r.stamps.contains_key(&u(2)), "the rest stay");
        assert_eq!(r.add((7, u(2), "x"), false, &c, late), None, "still quiet");
    }

    #[test]
    fn list_entries_match_by_uuid_value_or_name() {
        let id = u(5);
        assert!(same_entry(&id.to_string(), &id.simple().to_string()));
        assert!(same_entry("Steve", "steve"));
        assert!(!same_entry("Steve", &id.to_string()));
        assert!(!same_entry(&u(6).to_string(), &id.to_string()));
    }

    #[test]
    fn a_new_entity_id_for_a_present_player_is_no_event() {
        let (mut r, c, t) = (Range::default(), cfg(), Instant::now());
        assert!(r.add((1, u(1), "Ann"), false, &c, t).is_some());
        assert_eq!(r.add((2, u(1), "Ann"), false, &c, t), None);
        assert_eq!(r.remove(1, &c), None, "the old id is stale");
        assert!(r.remove(2, &c).is_some());
    }

    #[test]
    fn the_ignore_list_matches_names_and_uuids() {
        let c = VisualRange {
            ignore: vec!["ann".into(), u(2).to_string()],
            ..cfg()
        };
        assert!(c.listed(u(1), "Ann"));
        assert!(c.listed(u(2), "Bob"));
        assert!(!c.listed(u(3), "Cy"));
    }

    #[test]
    fn config_is_checked() {
        assert!(cfg().check(100).is_ok());
        let bad = |ignore: &str| VisualRange {
            ignore: vec![ignore.into()],
            ..cfg()
        };
        assert!(bad("a b").check(100).is_err());
        assert!(bad("").check(100).is_err());
        assert!(bad("waytoolongplayernamehere").check(100).is_err());
        assert!(bad(&u(5).to_string()).check(100).is_ok());
        let c = VisualRange {
            cooldown_s: 101,
            ..cfg()
        };
        assert!(c.check(100).is_err());
        let too_many = VisualRange {
            ignore: (0..257).map(|i| format!("p{i}")).collect(),
            ..cfg()
        };
        assert!(too_many.check(100).is_err());
    }
}
