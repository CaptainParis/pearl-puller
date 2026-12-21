//! What the admin changes while the bot runs (`/pp name`, `/pp home`,
//! `/pp whitelist` for who may attach, `/pp killaura`, `POST /base_name`),
//! kept in
//! `station.json` next to the chambers file. Each value set there wins
//! over the config; one never set comes from the config.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use azalea::BlockPos;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{config::Config, idle::AutoKill, registry::valid_label};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Station {
    /// `load <base_name>` pulls the sender's nearest chamber here. Empty:
    /// turned off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<Home>,
    /// Who may attach to the bot (the config's `attach.allow` otherwise).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attach_allow: Option<HashSet<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub killaura: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub killaura_range: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub killaura_mobs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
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
    /// The file's settings; none if it is missing. A broken file is
    /// reported and ignored (the config's settings apply).
    pub fn load(chambers_file: &Path) -> Self {
        let path = file(chambers_file);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                eprintln!("{} is broken, using the config: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, chambers_file: &Path) -> std::io::Result<()> {
        let path = file(chambers_file);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap_or_default())?;
        std::fs::rename(tmp, path)
    }

    pub fn base_name(&self, cfg: &Config) -> Option<String> {
        let name = self.base_name.as_deref().unwrap_or(&cfg.base_name).trim();
        valid_label(name).then(|| name.to_owned())
    }

    pub fn attach_allow(&self, cfg: &Config) -> HashSet<Uuid> {
        self.attach_allow.clone().unwrap_or_else(|| {
            cfg.attach
                .as_ref()
                .map(|a| a.allow.iter().copied().collect())
                .unwrap_or_default()
        })
    }

    /// The config's kill aura with this file's changes (checked).
    pub fn auto_kill(&self, cfg: &Config) -> AutoKill {
        let mut k = cfg.auto_kill.clone();
        if let Some(on) = self.killaura {
            k.enabled = on;
        }
        if let Some(r) = self.killaura_range {
            k.range = r;
        }
        if let Some(m) = &self.killaura_mobs {
            k.mobs.clone_from(m);
        }
        if let Some(t) = self.killaura_tps {
            k.tps_adapt = t;
        }
        if let Err(e) = k.check() {
            eprintln!("station.json kill aura: {e}; using the config's");
            return cfg.auto_kill.clone();
        }
        k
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
        let cfg = Config {
            base_name: "hogwarts".into(),
            whitelist: HashSet::from([Uuid::from_u128(1)]),
            ..Config::default()
        };
        let s = Station::load(&chambers);
        assert_eq!(s.base_name(&cfg), Some("hogwarts".into()));
        assert!(s.attach_allow(&cfg).is_empty(), "no attach in the config");
        let s = Station {
            base_name: Some(String::new()),
            attach_allow: Some(HashSet::from([Uuid::from_u128(2)])),
            killaura: Some(true),
            killaura_range: Some(3.0),
            home: Some(Home {
                pos: BlockPos::new(1, 2, 3),
                dimension: "minecraft:overworld".into(),
            }),
            ..Station::default()
        };
        s.save(&chambers).unwrap();
        let back = Station::load(&chambers);
        assert_eq!(back, s);
        assert_eq!(back.base_name(&cfg), None, "turned off stays off");
        assert!(back.attach_allow(&cfg).contains(&Uuid::from_u128(2)));
        let k = back.auto_kill(&cfg);
        assert!(k.enabled);
        assert_eq!(k.range, 3.0);
    }

    #[test]
    fn a_bad_kill_aura_change_keeps_the_configs() {
        let cfg = Config::default();
        let s = Station {
            killaura_range: Some(50.0),
            ..Station::default()
        };
        assert_eq!(s.auto_kill(&cfg).range, cfg.auto_kill.range);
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
