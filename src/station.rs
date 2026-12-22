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

use azalea::BlockPos;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{config::Config, registry::valid_label};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Home {
    pub pos: BlockPos,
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
                pos: BlockPos::new(1, 2, 3),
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
}
