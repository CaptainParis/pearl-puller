//! What the admin changes while the bot runs (`/pp home`, `/pp whitelist`
//! for who may attach, `/pp set`, `/pp killaura` and the other settings
//! commands, `POST /base_name`), kept in `station.json` next to the chambers
//! file. Each value set there wins over the config; one never set comes from
//! the config. Settings are in `settings` (see [`crate::settings`]); the old
//! `base_name` and `killaura*` fields are read and moved there.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::{Config, HomePos},
    registry::valid_label,
};

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Station {
    /// Config overrides by JSON path, as in config.json (see
    /// [`crate::settings`]).
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub settings: serde_json::Map<String, serde_json::Value>,
    /// Old field: moved to `settings.base_name` when loaded, never written.
    #[serde(skip_serializing)]
    pub base_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<Home>,
    /// Who may attach to the bot (the config's `attach.allow` otherwise).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attach_allow: Option<HashSet<Uuid>>,
    /// Who may only watch the bot (the config's `attach.spectator_allow`
    /// otherwise).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spectator_allow: Option<HashSet<Uuid>>,
    /// Who may change the locked settings, webhooks and the rest of what
    /// only an owner may do (see [`crate::owner`]). Unset: the config's
    /// first `attach.allow` entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owners: Option<Vec<Uuid>>,
    // old fields: moved to `settings.auto_kill` when loaded, never written
    #[serde(skip_serializing)]
    pub killaura: Option<bool>,
    #[serde(skip_serializing)]
    pub killaura_range: Option<f64>,
    #[serde(skip_serializing)]
    pub killaura_mobs: Option<Vec<String>>,
    #[serde(skip_serializing)]
    pub killaura_tps: Option<bool>,
}

impl std::fmt::Debug for Station {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Station")
            .field("settings_keys", &self.settings.len())
            .field("home", &self.home)
            .field("attach_allow", &self.attach_allow)
            .field("spectator_allow", &self.spectator_allow)
            .field("owners", &self.owners)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Home {
    pub pos: HomePos,
    pub dimension: String,
}

pub fn file(chambers_file: &Path) -> PathBuf {
    chambers_file.with_file_name("station.json")
}

impl Station {
    /// The file's settings; none if it is missing. An unreadable or broken
    /// file is an error: falling back to the config would quietly undo the
    /// admin's changes (and the next save would overwrite them).
    pub fn load(chambers_file: &Path) -> Result<Self, String> {
        let path = file(chambers_file);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("can't read {}: {e}", path.display())),
        };
        let mut s: Self = serde_json::from_slice(&bytes)
            .map_err(|e| {
                format!(
                    "{} is broken: {}",
                    path.display(),
                    crate::config::scrub(&e.to_string())
                )
            })?;
        s.migrate_old_fields();
        if s.home.as_ref().is_some_and(|h| !h.pos.is_valid()) {
            return Err(format!(
                "{} is broken: home must be finite coordinates within the world",
                path.display()
            ));
        }
        Ok(s)
    }

    pub fn save(&self, chambers_file: &Path) -> std::io::Result<()> {
        crate::registry::write_private(&file(chambers_file), &self.to_bytes()?)
    }

    /// The file's contents.
    pub fn to_bytes(&self) -> std::io::Result<Vec<u8>> {
        serde_json::to_vec_pretty(self).map_err(std::io::Error::other)
    }

    /// Move the old fields into `settings` (one already there wins). A
    /// bad kill aura value goes alone, the rest stays.
    fn migrate_old_fields(&mut self) {
        use serde_json::{Value, json};
        let mut old: Vec<(&str, Value)> = Vec::new();
        if let Some(name) = self.base_name.take() {
            match parse_name(&name) {
                Ok(n) => old.push(("base_name", json!(n.unwrap_or_default()))),
                Err(()) => eprintln!("station.json: base_name is not a name, ignored"),
            }
        }
        if let Some(on) = self.killaura.take() {
            old.push(("auto_kill.enabled", json!(on)));
        }
        if let Some(r) = self.killaura_range.take() {
            if r > 0.0 && r <= 6.0 {
                old.push(("auto_kill.range", json!(r)));
            } else {
                eprintln!("station.json: killaura_range out of range, ignored");
            }
        }
        if let Some(m) = self.killaura_mobs.take() {
            if m.is_empty() || crate::idle::Targets::parse(&m).is_err() {
                eprintln!("station.json: killaura_mobs has an unknown mob, ignored");
            } else {
                old.push(("auto_kill.mobs", json!(m)));
            }
        }
        if let Some(t) = self.killaura_tps.take() {
            old.push(("auto_kill.tps_adapt", json!(t)));
        }
        for (path, value) in old {
            if crate::settings::get_override(&self.settings, path).is_none() {
                crate::settings::set_override(&mut self.settings, path, value);
            }
        }
    }

    pub fn attach_allow(&self, cfg: &Config) -> HashSet<Uuid> {
        self.attach_allow.clone().unwrap_or_else(|| {
            cfg.attach
                .as_ref()
                .map(|a| a.allow.iter().copied().collect())
                .unwrap_or_default()
        })
    }

    pub fn spectator_allow(&self, cfg: &Config) -> HashSet<Uuid> {
        self.spectator_allow.clone().unwrap_or_else(|| {
            cfg.attach
                .as_ref()
                .map(|a| a.spectator_allow.iter().copied().collect())
                .unwrap_or_default()
        })
    }
}

/// Who may pull: the config's `whitelist` (empty: everyone, for their own
/// chambers).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Whitelist {
    pub on: bool,
    pub players: HashSet<Uuid>,
}

impl Whitelist {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            on: !cfg.whitelist.is_empty(),
            players: cfg.whitelist.clone(),
        }
    }

    pub fn allows(&self, player: Uuid) -> bool {
        !self.on || self.players.contains(&player)
    }
}

/// The admin's text as a base name: `off` or nothing is none, else a
/// valid label.
pub fn parse_name(text: &str) -> Result<Option<String>, ()> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("off") {
        return Ok(None);
    }
    if valid_label(text) {
        Ok(Some(text.to_owned()))
    } else {
        Err(())
    }
}

/// Whether `word` is the base name (case ignored).
pub fn is_base(base: Option<&str>, word: &str) -> bool {
    base.is_some_and(|b| b.eq_ignore_ascii_case(word))
}

/// Owners: the pilots who may also change what only config.json could
/// (the locked settings, secrets, webhooks) and restart the bot. They are
/// kept in `station.json` (`owners`, in order).
pub mod owner {
    use std::collections::HashSet;

    use uuid::Uuid;

    use super::Station;
    use crate::config::Config;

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
        match &station.owners {
            Some(list) => list.contains(&who),
            None => default_owner(cfg, allow) == Some(who),
        }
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
        let rest: Vec<Uuid> = owners.iter().copied().filter(|u| *u != who).collect();
        if rest.len() == owners.len() {
            return Ok(None);
        }
        if rest.is_empty() {
            return Err(Refused::Last);
        }
        Ok(Some(rest))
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
            assert!(owners(&st, &c, &allow(&[6])).is_empty());
            assert!(owners(&st, &Config::default(), &allow(&[5])).is_empty());
            assert!(owners(&st, &cfg(&[]), &allow(&[5])).is_empty());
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
            let none = cfg(&[]);
            let a2 = allow(&[7, 8]);
            assert_eq!(claim(&st, &none, &a2, u(8)), Some(vec![u(8)]));
            assert_eq!(claim(&st, &none, &a2, u(9)), None);
            let stored = Station {
                owners: Some(vec![u(5)]),
                ..Station::default()
            };
            assert_eq!(claim(&stored, &c, &a, u(5)), None);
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
            assert_eq!(removed(&[u(1), u(1)], u(1)), Err(Refused::Last));
            assert_eq!(removed(&[u(1), u(2)], u(1)), Ok(Some(vec![u(2)])));
            assert_eq!(removed(&[u(1), u(2)], u(3)), Ok(None), "not an owner");
            assert_eq!(added(&[u(1)], u(2)), Ok(Some(vec![u(1), u(2)])));
            assert_eq!(added(&[u(1)], u(1)), Ok(None));
            let full: Vec<Uuid> = (0..MAX_OWNERS as u128).map(u).collect();
            assert_eq!(added(&full, u(99)), Err(Refused::Full));
            assert!(Refused::Last.text().contains("last owner"));
        }

        #[test]
        fn empty_stored_owners_fails_closed() {
            let c = cfg(&[5]);
            let a = allow(&[5]);
            let st = Station {
                owners: Some(vec![]),
                ..Station::default()
            };
            assert!(owners(&st, &c, &a).is_empty());
            assert!(!is_owner(&st, &c, &a, u(5)));
            assert_eq!(claim(&st, &c, &a, u(5)), None);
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
            Station::default().save(&chambers).unwrap();
            let text = std::fs::read_to_string(crate::station::file(&chambers)).unwrap();
            assert!(!text.contains("owners"), "{text}");
            assert_eq!(Station::load(&chambers).unwrap().owners, None);
        }

        #[test]
        fn nobody_but_the_first_listed_becomes_the_bootstrap_owner() {
            let c = cfg(&[5, 6]);
            let st = Station::default();
            let without_first = allow(&[6]);
            assert_eq!(claim(&st, &c, &without_first, u(6)), None);
            assert_eq!(claim(&st, &c, &without_first, u(5)), None, "can't attach");
            assert_eq!(claim(&st, &c, &allow(&[5, 6]), u(5)), Some(vec![u(5)]));
            let none = cfg(&[]);
            assert_eq!(claim(&st, &none, &allow(&[7, 8]), u(7)), Some(vec![u(7)]));
            assert_eq!(claim(&st, &none, &allow(&[7, 8]), u(9)), None, "not allowed");
            assert_eq!(
                claim(&st, &Config::default(), &allow(&[7]), u(7)),
                Some(vec![u(7)])
            );
            assert_eq!(claim(&st, &Config::default(), &allow(&[]), u(7)), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pearl_puller_station_{}_{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let chambers = d.join("chambers.json");
        let _ = std::fs::remove_file(file(&chambers));
        chambers
    }

    #[test]
    fn the_file_wins_over_the_config_and_survives_a_restart() {
        let chambers = dir("wins");
        let cfg = Config::default();
        let s = Station::load(&chambers).unwrap();
        assert!(s.attach_allow(&cfg).is_empty(), "no attach in the config");
        let mut s = Station {
            attach_allow: Some(HashSet::from([Uuid::from_u128(2)])),
            home: Some(Home {
                pos: HomePos::new(1.25, 2.5, 3.75),
                dimension: "minecraft:overworld".into(),
            }),
            ..Station::default()
        };
        crate::settings::set_override(&mut s.settings, "base_name", "castle".into());
        crate::settings::set_override(&mut s.settings, "auto_kill.range", 3.0.into());
        s.save(&chambers).unwrap();
        let back = Station::load(&chambers).unwrap();
        assert_eq!(back, s);
        assert!(back.attach_allow(&cfg).contains(&Uuid::from_u128(2)));

        let legacy_dir = dir("legacy_home");
        std::fs::write(
            file(&legacy_dir),
            br#"{"home": {"pos": [1, 2, 3], "dimension": "minecraft:overworld"}}"#,
        )
        .unwrap();
        let legacy = Station::load(&legacy_dir).unwrap();
        assert_eq!(
            legacy.home.as_ref().map(|h| h.pos),
            Some(HomePos::new(1.5, 2.0, 3.5))
        );
    }

    #[test]
    fn the_watch_list_is_kept_and_unset_means_the_config() {
        let chambers = dir("watch");
        let cfg = Config::parse(
            &serde_json::json!({"attach": {"bind": "127.0.0.1:25570",
                "spectator_allow": [Uuid::from_u128(7)]}})
            .to_string(),
        )
        .unwrap();
        let s = Station::load(&chambers).unwrap();
        assert_eq!(s.spectator_allow(&cfg), HashSet::from([Uuid::from_u128(7)]));
        assert!(s.spectator_allow(&Config::default()).is_empty());
        let s = Station {
            spectator_allow: Some(HashSet::new()),
            ..Station::default()
        };
        s.save(&chambers).unwrap();
        let back = Station::load(&chambers).unwrap();
        assert_eq!(back, s);
        assert!(back.spectator_allow(&cfg).is_empty(), "emptied on purpose");
    }

    #[test]
    fn the_old_fields_move_into_settings() {
        use serde_json::json;
        let chambers = dir("old");
        std::fs::write(
            file(&chambers),
            br#"{"base_name": "castle", "killaura": true, "killaura_range": 3.0,
                 "killaura_mobs": ["zombie"], "killaura_tps": false,
                 "settings": {"auto_kill": {"range": 2.0}}}"#,
        )
        .unwrap();
        let s = Station::load(&chambers).unwrap();
        let get = |p| crate::settings::get_override(&s.settings, p).cloned();
        assert_eq!(get("base_name"), Some(json!("castle")));
        assert_eq!(get("auto_kill.enabled"), Some(json!(true)));
        assert_eq!(get("auto_kill.mobs"), Some(json!(["zombie"])));
        assert_eq!(get("auto_kill.tps_adapt"), Some(json!(false)));
        assert_eq!(
            get("auto_kill.range"),
            Some(json!(2.0)),
            "a new setting wins"
        );
        // saved the new way only
        s.save(&chambers).unwrap();
        let text = std::fs::read_to_string(file(&chambers)).unwrap();
        assert!(!text.contains("killaura"), "{text}");
        assert_eq!(Station::load(&chambers).unwrap(), s);
        // an old base name that was turned off stays off
        std::fs::write(file(&chambers), br#"{"base_name": ""}"#).unwrap();
        let s = Station::load(&chambers).unwrap();
        assert_eq!(
            crate::settings::get_override(&s.settings, "base_name"),
            Some(&json!(""))
        );
    }

    #[test]
    fn a_broken_file_is_an_error_and_a_bad_value_goes_alone() {
        let chambers = dir("broken");
        std::fs::write(file(&chambers), b"{oops").unwrap();
        assert!(Station::load(&chambers).is_err());
        std::fs::write(
            file(&chambers),
            br#"{"base_name": "castle", "killaura_range": 50, "killaura_mobs": ["nope"]}"#,
        )
        .unwrap();
        let s = Station::load(&chambers).unwrap();
        let get = |p| crate::settings::get_override(&s.settings, p);
        assert_eq!(
            (get("auto_kill.range"), get("auto_kill.mobs")),
            (None, None)
        );
        assert_eq!(get("base_name"), Some(&serde_json::json!("castle")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            s.save(&chambers).unwrap();
            let mode = std::fs::metadata(file(&chambers))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn parses_the_admins_name() {
        assert_eq!(parse_name(" Hogwarts "), Ok(Some("Hogwarts".into())));
        assert_eq!(parse_name("off"), Ok(None));
        assert_eq!(parse_name("two words"), Err(()));
        assert!(is_base(Some("hogwarts"), "HOGWARTS"));
        assert!(!is_base(None, "hogwarts"));
    }

    #[test]
    fn debug_redacts_station_settings() {
        let mut s = Station::default();
        crate::settings::set_override(&mut s.settings, "api.admin_password", "hunter2pw".into());
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("hunter2pw"), "{dbg}");
    }
}
