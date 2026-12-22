//! config.json is read again when it changes: no restart needed. The few
//! settings the bot only reads at startup (its account, the server, the API
//! and attach listeners, the chambers file) keep their running values and
//! wait for a restart.

use std::{path::PathBuf, sync::Arc, time::Duration, time::SystemTime};

use serde_json::Value;

use crate::{State, settings};

/// How often the file's modification time is looked at.
const EVERY: Duration = Duration::from_secs(10);

/// Top-level keys only read at startup.
const AT_START: &[&str] = &[
    "server",
    "account",
    "auth",
    "auth_cache",
    "api",
    "chambers_file",
];
/// Under `attach`, the keys that change live; the rest wait for a restart.
const ATTACH_LIVE: &[&str] = &["commands", "chat_prefix", "allow", "spectator_allow"];

pub fn start(state: State, path: PathBuf) {
    tokio::spawn(async move {
        let mut seen = modified(&path).await;
        loop {
            tokio::time::sleep(EVERY).await;
            let now = modified(&path).await;
            if now.is_none() || now == seen {
                continue;
            }
            seen = now;
            // an editor may still be writing it
            tokio::time::sleep(Duration::from_millis(300)).await;
            seen = modified(&path).await.or(seen);
            let (state, path) = (state.clone(), path.clone());
            let _ = tokio::task::spawn_blocking(move || reload(&state, &path)).await;
        }
    });
}

async fn modified(path: &PathBuf) -> Option<SystemTime> {
    tokio::fs::metadata(path)
        .await
        .and_then(|m| m.modified())
        .ok()
}

fn reload(state: &State, path: &PathBuf) {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => return println!("config.json changed but can't be read: {e}"),
    };
    let new: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            return println!("config.json changed but isn't valid JSON, kept the old one: {e}");
        }
    };
    if !new.is_object() {
        return println!("config.json changed but isn't a JSON object, kept the old one");
    }
    let _tx = state.station_tx.lock();
    let old = state.base();
    if new == old.file {
        return;
    }
    let (file, waiting) = hold(&old.file, &new);
    let base = Arc::new(settings::Base {
        file,
        boot: old.boot.clone(),
    });
    let over = state.inner.lock().station.settings.clone();
    let live = match settings::check(&base, &over) {
        Ok(live) => live,
        Err(e) => return println!("config.json not applied, kept the old one: {e}"),
    };
    let mut inner = state.inner.lock();
    if inner.station.attach_allow.is_none() {
        let allow = inner.station.attach_allow(&live);
        if allow != inner.attach_allow {
            if let Some(handle) = &state.attach {
                handle.set_allow(allow.iter().copied());
            }
            inner.attach_allow = allow;
        }
    }
    if inner.station.spectator_allow.is_none() {
        inner.spectator_allow = inner.station.spectator_allow(&live);
    }
    for w in &live.warnings {
        println!("warning: config: {w}");
    }
    *state.base.write() = base;
    settings::apply(state, &mut inner, live);
    drop(inner);
    if waiting.is_empty() {
        println!("config.json reloaded");
    } else {
        println!(
            "config.json reloaded; {} apply after a restart",
            waiting.join(", ")
        );
    }
}

/// `new` with the startup-only keys kept as in `old`, and the keys that
/// changed among them.
pub fn hold(old: &Value, new: &Value) -> (Value, Vec<String>) {
    let mut out = new.clone();
    let mut waiting = Vec::new();
    let Some(obj) = out.as_object_mut() else {
        return (out, waiting);
    };
    for key in AT_START {
        keep(obj, old, key, &mut waiting);
    }
    let (old_attach, new_attach) = (old.get("attach"), new.get("attach"));
    match (old_attach, new_attach) {
        (Some(Value::Object(o)), Some(Value::Object(n))) => {
            let mut merged = o.clone();
            for key in ATTACH_LIVE {
                match n.get(*key) {
                    Some(v) => merged.insert((*key).to_owned(), v.clone()),
                    None => merged.remove(*key),
                };
            }
            let changed = o
                .iter()
                .chain(n.iter())
                .any(|(k, _)| !ATTACH_LIVE.contains(&k.as_str()) && o.get(k) != n.get(k));
            if changed {
                waiting.push("attach".to_owned());
            }
            obj.insert("attach".to_owned(), Value::Object(merged));
        }
        _ => keep(obj, old, "attach", &mut waiting),
    }
    (out, waiting)
}

fn keep(
    obj: &mut serde_json::Map<String, Value>,
    old: &Value,
    key: &str,
    waiting: &mut Vec<String>,
) {
    let was = old.get(key);
    if obj.get(key) != was {
        waiting.push(key.to_owned());
    }
    match was {
        Some(v) => obj.insert(key.to_owned(), v.clone()),
        None => obj.remove(key),
    };
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::hold;

    #[test]
    fn startup_keys_wait_and_the_rest_apply() {
        let old = json!({"server": "a", "reach": 4.0, "api": {"enabled": false},
            "attach": {"bind": "127.0.0.1:1", "commands": ["status"]}});
        let new = json!({"server": "b", "reach": 3.0, "api": {"enabled": true},
            "attach": {"bind": "127.0.0.1:2", "commands": ["status", "esp"], "chat_prefix": "?"}});
        let (file, waiting) = hold(&old, &new);
        assert_eq!(file["server"], "a");
        assert_eq!(file["api"], json!({"enabled": false}));
        assert_eq!(file["reach"], 3.0);
        assert_eq!(file["attach"]["bind"], "127.0.0.1:1");
        assert_eq!(file["attach"]["commands"], json!(["status", "esp"]));
        assert_eq!(file["attach"]["chat_prefix"], "?");
        assert_eq!(waiting, ["server", "api", "attach"]);
    }

    #[test]
    fn nothing_waits_when_only_live_keys_change() {
        let old = json!({"server": "a", "attach": {"bind": "127.0.0.1:1"}});
        let new = json!({"server": "a", "base_name": "hogwarts",
            "attach": {"bind": "127.0.0.1:1", "allow": []}});
        let (file, waiting) = hold(&old, &new);
        assert!(waiting.is_empty());
        assert_eq!(file["base_name"], "hogwarts");
        assert_eq!(file["attach"]["allow"], json!([]));
    }

    #[test]
    fn attach_turned_on_or_off_waits() {
        let old = json!({});
        let new = json!({"attach": {"bind": "127.0.0.1:1"}});
        let (file, waiting) = hold(&old, &new);
        assert!(file.get("attach").is_none());
        assert_eq!(waiting, ["attach"]);
    }

    #[test]
    fn the_watch_list_applies_and_the_spectator_cap_waits() {
        let old = json!({"attach": {"bind": "127.0.0.1:1", "max_spectators": 4}});
        let new = json!({"attach": {"bind": "127.0.0.1:1", "max_spectators": 8,
            "spectator_allow": ["069a79f4-44e9-4726-a5be-fca90e38aaf5"]}});
        let (file, waiting) = hold(&old, &new);
        assert_eq!(file["attach"]["max_spectators"], 4);
        assert_eq!(
            file["attach"]["spectator_allow"],
            json!(["069a79f4-44e9-4726-a5be-fca90e38aaf5"])
        );
        assert_eq!(waiting, ["attach"]);
        let (_, waiting) = hold(
            &old,
            &json!({"attach": {"bind": "127.0.0.1:1",
            "max_spectators": 4, "spectator_allow": []}}),
        );
        assert!(waiting.is_empty());
    }

    #[test]
    fn reload_applies_live_changes_and_rejects_bad_or_non_object_json() {
        let (state, _unused, dir) = crate::settings::tests::state_in(
            "reload_live",
            json!({"reach": 4.0, "whitelist": ["00000000-0000-0000-0000-000000000001"]}),
        );
        crate::settings::set_override(
            &mut state.inner.lock().station.settings,
            "base_name",
            json!("kept"),
        );
        let path = std::path::Path::new(&dir).join("config.json");
        for bad in ["{oops", "null", "[]", "42", "\"hi\""] {
            std::fs::write(&path, bad).unwrap();
            super::reload(&state, &path);
            assert_eq!(state.cfg().reach, 4.0, "{bad}");
            assert!(!state.cfg().whitelist.is_empty(), "{bad}");
        }
        std::fs::write(
            &path,
            json!({"reach": 3.5, "whitelist": ["00000000-0000-0000-0000-000000000001"]}).to_string(),
        )
        .unwrap();
        super::reload(&state, &path);
        assert_eq!(state.cfg().reach, 3.5);
        assert_eq!(state.cfg().base_name, "kept");
        let _ = std::fs::remove_dir_all(dir);
    }
}
