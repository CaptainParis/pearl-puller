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
        if let Some(bad) = self.ignore.iter().find(|e| !valid_entry(e)) {
            return Err(format!(
                "visual_range.ignore: {bad:?} is not a player name or UUID"
            ));
        }
        if self.cooldown_s > max_seconds {
            return Err(format!(
                "visual_range.cooldown_s must be at most {max_seconds} (a day)"
            ));
        }
        Ok(())
    }

    /// Whether `ignore` lists this player by UUID or name.
    pub fn listed(&self, uuid: Uuid, name: &str) -> bool {
        listed(&self.ignore, uuid, name)
    }
}

/// Whether `list` (names or UUIDs) has this player.
pub fn listed(list: &[String], uuid: Uuid, name: &str) -> bool {
    list.iter().any(|e| {
        e.parse::<Uuid>()
            .map_or_else(|_| e.eq_ignore_ascii_case(name), |u| u == uuid)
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
    pub fn clear(&mut self) {
        self.present.clear();
        self.by_id.clear();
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
            self.by_id.insert(id, uuid);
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
            if self.stamps.len() >= MAX_STAMPS {
                self.stamps
                    .retain(|_, t| now.saturating_duration_since(*t) < cooldown);
                if self.stamps.len() >= MAX_STAMPS {
                    self.stamps.clear();
                }
            }
            self.stamps.insert(uuid, now);
        }
        self.present.insert(
            uuid,
            Present {
                id,
                name: name.to_owned(),
                announced,
            },
        );
        self.by_id.insert(id, uuid);
        (announced && cfg.enter).then(|| Alert::Entered(uuid, name.to_owned()))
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
        r.clear();
        assert!(r.is_empty());
        assert_eq!(r.remove(1, &c), None, "no leave for a cleared world");
        let soon = t + Duration::from_secs(10);
        assert_eq!(r.add((7, u(1), "Ann"), false, &c, soon), None);
        let later = t + Duration::from_secs(100);
        r.clear();
        assert!(r.add((7, u(1), "Ann"), false, &c, later).is_some());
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
    }
}
