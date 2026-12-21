//! The bot's base name: `load <name>` pulls the sender's nearest chamber at
//! this bot, so a chamber needs no label of its own. It covers every
//! chamber, those saved before it was set too.
//!
//! The config's `base_name` is the default; the admin can change it while
//! the bot runs (`/pp base`, `POST /base_name`), which is kept in
//! `base_name.txt` next to the chambers file and wins over the config.

use std::path::{Path, PathBuf};

use crate::registry::valid_label;

/// The file the admin's choice is kept in. Empty: no base name.
pub fn file(chambers_file: &Path) -> PathBuf {
    chambers_file.with_file_name("base_name.txt")
}

/// The base name at start: the admin's file if there is one, else the
/// config's. Not a valid label: none.
pub fn load(chambers_file: &Path, config: &str) -> Option<String> {
    let name = std::fs::read_to_string(file(chambers_file))
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| config.trim().to_owned());
    valid_label(&name).then_some(name)
}

/// Keep the admin's choice (`None` turns it off).
pub fn save(chambers_file: &Path, name: Option<&str>) -> std::io::Result<()> {
    std::fs::write(file(chambers_file), name.unwrap_or(""))
}

/// The admin's text as a base name: `off` or nothing is none, else a
/// valid label.
pub fn parse(text: &str) -> Result<Option<String>, ()> {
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
pub fn is(base: Option<&str>, word: &str) -> bool {
    base.is_some_and(|b| b.eq_ignore_ascii_case(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_admins_file_wins_over_the_config() {
        let dir = std::env::temp_dir().join(format!("pearl_puller_base_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let chambers = dir.join("chambers.json");
        let _ = std::fs::remove_file(file(&chambers));
        assert_eq!(load(&chambers, "hogwarts"), Some("hogwarts".into()));
        assert_eq!(load(&chambers, ""), None);
        assert_eq!(load(&chambers, "no spaces"), None);
        save(&chambers, Some("castle")).unwrap();
        assert_eq!(load(&chambers, "hogwarts"), Some("castle".into()));
        save(&chambers, None).unwrap();
        assert_eq!(load(&chambers, "hogwarts"), None, "turned off stays off");
    }

    #[test]
    fn parses_the_admins_text() {
        assert_eq!(parse(" Hogwarts "), Ok(Some("Hogwarts".into())));
        assert_eq!(parse("off"), Ok(None));
        assert_eq!(parse(""), Ok(None));
        assert_eq!(parse("two words"), Err(()));
        assert!(is(Some("hogwarts"), "HOGWARTS"));
        assert!(!is(None, "hogwarts"));
    }
}
