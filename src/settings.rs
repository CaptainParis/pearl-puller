//! Every config option as a setting by JSON path (`auto_kill.range`). The
//! admin's changes are `settings` in `station.json`: an object shaped like
//! config.json, merged over it. A change is checked by parsing the merged
//! config like at startup; a bad one is refused and nothing changes.
//!
//! Most settings apply at once ([`apply`]). The rest are restart-only: kept
//! in station.json and applied at the next start (the running config keeps
//! the value it started with). Secrets are never shown, and what could cut
//! the bot off or open it up is set in config.json, or by an owner (see
//! [`crate::owner`]) in game: those are kept for the next start.

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use serde_json::{Map, Value, json};

use crate::{Inner, State, config::Config, station};

pub type Overrides = Map<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Applies at once.
    Live,
    /// Applies at the next login.
    Login,
    /// Never shown or set here.
    Secret,
    /// Only config.json can set it.
    Locked,
}

const SECRET: &[&str] = &[
    "account",
    "api.users",
    "api.admin_password",
    "api.peer_password",
    "webhooks",
    "tasks",
];
const LOCKED: &[&str] = &[
    "chambers_file",
    "server",
    "auth",
    "auth_cache",
    "api",
    "attach",
    "home",
];
const LIVE_IN_RESTART: &[&str] = &["attach.commands", "attach.chat_prefix"];
/// The webhooks: a secret that applies at once (`/pp webhook`).
pub const WEBHOOKS: &str = "webhooks";
/// The tasks: a secret too (a command may hold one) that applies at once
/// (`/pp tasks`).
pub const TASKS: &str = "tasks";
/// Secrets an owner may set (and never sees again).
const OWNER_SECRET: &[&str] = &["account", "api.admin_password", "api.peer_password"];
const LOGIN: &[&str] = &["view_distance"];
/// Live settings only an owner may change.
const OWNER_ONLY: &[&str] = &[
    "action_limiter",
    "chat_history",
    "coord_obf",
    "spectators.enabled",
    "attach.commands",
    "attach.chat_prefix",
];
/// Never said in chat: spectators read what the bot says.
const HIDDEN: &[&str] = &["coord_obf", "coord_obf.offset_x", "coord_obf.offset_z"];

fn under(path: &str, rule: &str) -> bool {
    path == rule || path.strip_prefix(rule).is_some_and(|r| r.starts_with('.'))
}

/// How `path` applies. A group that holds a secret counts as secret.
pub fn kind(path: &str) -> Kind {
    kind_of(&normalize(path), true)
}

fn kind_of(path: &str, groups: bool) -> Kind {
    let any = |rules: &[&str]| rules.iter().any(|r| under(path, r));
    if groups && (path.is_empty() || SECRET.iter().any(|r| under(r, path))) {
        return Kind::Secret;
    }
    if any(SECRET) {
        Kind::Secret
    } else if any(LIVE_IN_RESTART) {
        Kind::Live
    } else if any(LOCKED) {
        Kind::Locked
    } else if any(LOGIN) {
        Kind::Login
    } else {
        Kind::Live
    }
}

impl Kind {
    /// Whether a change of this kind waits for a restart (the ones an owner
    /// may set but a pilot may not are the locked and secret ones).
    pub fn waits(self) -> bool {
        matches!(self, Self::Locked | Self::Secret)
    }
}

/// What the running config and the overrides are checked against: config.json
/// as read at startup and the overrides then.
#[derive(Clone, Default)]
pub struct Base {
    pub file: Value,
    pub boot: Overrides,
}

/// Objects replaced whole by an override, not merged key by key: a user
/// left out of the override is a user removed.
const REPLACED: &[&str] = &["api.users"];

pub fn merge(base: &mut Value, over: &Value) {
    merge_at(base, over, "");
}

fn merge_at(base: &mut Value, over: &Value, path: &str) {
    match (base, over) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                let at = join(path, k);
                match b.get_mut(k) {
                    Some(bv) if !REPLACED.contains(&at.as_str()) => merge_at(bv, v, &at),
                    _ => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (b, o) => *b = o.clone(),
    }
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

/// The part of `over` that applies live (`want_live`) or only at a restart.
fn pick(over: &Overrides, prefix: &str, want_live: bool) -> Overrides {
    let mut out = Map::new();
    for (k, v) in over {
        let path = join(prefix, k);
        // a group with live settings inside a restart-only one
        let holds_live = LIVE_IN_RESTART
            .iter()
            .any(|r| under(r, &path) && *r != path);
        let part = match v {
            Value::Object(o) if holds_live => {
                let sub = pick(o, &path, want_live);
                (!sub.is_empty()).then_some(Value::Object(sub))
            }
            _ => {
                // the webhooks are a secret that applies at once
                let live = matches!(kind_of(&path, false), Kind::Live | Kind::Login)
                    || path == WEBHOOKS
                    || path == TASKS;
                (live == want_live).then(|| v.clone())
            }
        };
        if let Some(part) = part {
            out.insert(k.clone(), part);
        }
    }
    out
}

/// The config the bot runs: config.json, the restart-only settings as they
/// were at startup and the live ones now.
fn live_value(base: &Base, over: &Overrides) -> Value {
    let mut v = base.file.clone();
    merge(&mut v, &Value::Object(pick(&base.boot, "", false)));
    merge(&mut v, &Value::Object(pick(over, "", true)));
    v
}

fn parse(v: &Value) -> Result<Config, String> {
    Config::parse_live(v.clone()).map_err(|e| crate::config::scrub(&e.to_string()))
}

/// Parse config.json with `over` on top, both as it will be at the next
/// start and as it is now. The live config if both are fine.
pub fn check(base: &Base, over: &Overrides) -> Result<Config, String> {
    if !base.file.is_object() {
        return Err("config must be a JSON object".to_owned());
    }
    let mut full = base.file.clone();
    merge(&mut full, &Value::Object(over.clone()));
    let cfg = parse(&full)?;
    if pick(over, "", false) == pick(&base.boot, "", false) {
        return Ok(cfg);
    }
    parse(&live_value(base, over))
}

/// The key a config error says is not known (`unknown field `x``).
fn unknown_key(error: &str) -> Option<&str> {
    let rest = error.split_once("unknown field `")?.1;
    rest.split_once('`').map(|(key, _)| key)
}

/// The base and config to start with. Settings from station.json that don't
/// make a good config are dropped whole (the file is copied to
/// `station.json.bad-<time>` first) so a bad value set in game can't stop the
/// bot from starting; config.json alone must be fine. A setting that doesn't
/// exist is an error, as a corrupt station.json is.
pub fn boot(
    file: Value,
    station: &mut station::Station,
    chambers_file: &std::path::Path,
) -> Result<(Base, Config), String> {
    let mut base = Base {
        file,
        boot: station.settings.clone(),
    };
    let fallback = check(
        &Base {
            file: base.file.clone(),
            boot: Map::new(),
        },
        &Map::new(),
    )?;
    match check(&base, &base.boot) {
        Ok(cfg) => Ok((base, cfg)),
        Err(e) if base.boot.is_empty() => Err(e),
        Err(e) if unknown_key(&e).is_some() => Err(format!(
            "{} has a setting that doesn't exist: `{}` (fix or delete it)",
            station::file(chambers_file).display(),
            unknown_key(&e).unwrap_or_default()
        )),
        Err(e) => {
            eprintln!("ERROR: bad settings in station.json: {e}");
            let path = station::file(chambers_file);
            let bad = path.with_file_name(format!("station.json.bad-{}", crate::unix_now()));
            match std::fs::read(&path).and_then(|b| crate::registry::write_private(&bad, &b)) {
                Ok(()) => eprintln!("ERROR: the file is kept as {}", bad.display()),
                Err(e) => eprintln!("ERROR: can't keep a copy of station.json: {e}"),
            }
            eprintln!("ERROR: starting with config.json only: the settings are dropped");
            station.settings = Map::new();
            base.boot = Map::new();
            if let Err(e) = station.save(chambers_file) {
                eprintln!("ERROR: can't rewrite station.json: {e}");
            }
            Ok((base, fallback))
        }
    }
}

// paths

/// `Auto-Kill.Range` as `auto_kill.range`.
/// Empty parts are dropped: `api..users` is `api.users`.
pub fn normalize(path: &str) -> String {
    let path = path.trim().to_ascii_lowercase().replace('-', "_");
    segments(&path).collect::<Vec<_>>().join(".")
}

fn segments(path: &str) -> impl Iterator<Item = &str> {
    path.split('.').filter(|s| !s.is_empty())
}

pub fn get_override<'a>(over: &'a Overrides, path: &str) -> Option<&'a Value> {
    let mut segs = segments(path);
    let mut cur = over.get(segs.next()?)?;
    for s in segs {
        cur = cur.as_object()?.get(s)?;
    }
    Some(cur)
}

pub fn set_override(over: &mut Overrides, path: &str, value: Value) {
    let segs: Vec<&str> = segments(path).collect();
    let Some((last, parents)) = segs.split_last() else {
        return;
    };
    let mut cur = over;
    for s in parents {
        let next = cur
            .entry((*s).to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !next.is_object() {
            *next = Value::Object(Map::new());
        }
        cur = next.as_object_mut().unwrap_or_else(|| unreachable!());
    }
    cur.insert((*last).to_owned(), value);
}

/// Removes the override at `path` (and groups left empty). Whether there
/// was one.
pub fn unset_override(over: &mut Overrides, path: &str) -> bool {
    fn rec(m: &mut Overrides, segs: &[&str]) -> bool {
        let Some((first, rest)) = segs.split_first() else {
            return false;
        };
        if rest.is_empty() {
            return m.remove(*first).is_some();
        }
        let Some(Value::Object(sub)) = m.get_mut(*first) else {
            return false;
        };
        let removed = rec(sub, rest);
        if sub.is_empty() {
            m.remove(*first);
        }
        removed
    }
    let segs: Vec<&str> = segments(path).collect();
    rec(over, &segs)
}

/// Every setting with its default, and every part of attach (it is not in
/// the config's own tree). An empty object takes any key below it.
fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let mut v = serde_json::to_value(Config::default()).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.insert("attach".into(), attach_stub());
            o.insert("account".into(), json!(""));
            o.insert("webhooks".into(), json!({}));
            o.insert("tasks".into(), json!({}));
            if let Some(api) = o.get_mut("api").and_then(Value::as_object_mut) {
                api.insert("users".into(), json!({}));
                api.insert("admin_password".into(), json!(""));
                api.insert("peer_password".into(), json!(""));
            }
        }
        v
    })
}

fn attach_stub() -> Value {
    let defaults = crate::config::attach_defaults();
    json!({
        "bind": null,
        "client_auth": "online",
        "allow": [],
        "spectator_allow": [],
        "max_spectators": crate::config::DEFAULT_MAX_SPECTATORS,
        "allow_public_bind": false,
        "commands": defaults.0,
        "chat_prefix": defaults.1,
        "refresh": "on",
        "server_list": crate::server_list::ServerListConfig::default(),
    })
}

pub fn lookup<'a>(tree: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = tree;
    for s in segments(path) {
        cur = match cur {
            Value::Object(o) => o.get(s)?,
            Value::Array(a) => a.get(s.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn exists(path: &str) -> bool {
    let mut cur = schema();
    for s in segments(path) {
        cur = match cur {
            Value::Object(o) if o.is_empty() => return true,
            Value::Object(o) => match o.get(s) {
                Some(v) => v,
                None => return false,
            },
            _ => return false,
        };
    }
    true
}

fn collect(v: &Value, prefix: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(o) if !o.is_empty() => {
            for (k, v) in o {
                let p = join(prefix, k);
                out.push(p.clone());
                collect(v, &p, out);
            }
        }
        _ => {}
    }
}

/// Every known path (groups too), without the secret ones.
fn all_paths() -> &'static [String] {
    static PATHS: OnceLock<Vec<String>> = OnceLock::new();
    PATHS.get_or_init(|| {
        let mut out = Vec::new();
        collect(schema(), "", &mut out);
        out.retain(|p| kind(p) != Kind::Secret);
        out
    })
}

/// `path` as a known setting: itself, or the one setting whose path ends
/// with it (`eat_below` for `supplies.eat_below`).
pub fn resolve(path: &str) -> Result<String, String> {
    let path = normalize(path);
    if path.is_empty() || exists(&path) {
        return Ok(path);
    }
    let suffix = format!(".{path}");
    let ends: Vec<&String> = all_paths()
        .iter()
        .filter(|p| p.ends_with(&suffix))
        .collect();
    match ends.as_slice() {
        [one] => Ok((*one).clone()),
        [] => {
            let hint = suggest(&path)
                .map(|p| format!(", did you mean {p}?"))
                .unwrap_or_default();
            Err(format!("no setting {path}{hint}"))
        }
        many => {
            let list: Vec<&str> = many.iter().take(4).map(|p| p.as_str()).collect();
            Err(format!("{path} could be {}", list.join(", ")))
        }
    }
}

// closest names

/// The known path nearest to `path`, also by its last name without
/// underscores (`eatbelow` for `supplies.eat_below`).
fn suggest(path: &str) -> Option<&'static str> {
    if let Some(p) = closest(path, all_paths().iter().map(String::as_str), 3) {
        return Some(p);
    }
    let squash = |p: &str| p.rsplit('.').next().unwrap_or(p).replace('_', "");
    let keys: Vec<(String, &'static str)> = all_paths()
        .iter()
        .map(|p| (squash(p), p.as_str()))
        .collect();
    let word = squash(path);
    let key = closest(&word, keys.iter().map(|(k, _)| k.as_str()), 2)?;
    keys.iter().find(|(k, _)| k == key).map(|(_, p)| *p)
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let keep = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(keep + 1);
            prev = keep;
        }
    }
    row[b.len()]
}

/// The name nearest to `word`: one that starts with it, else within `max`
/// edits.
pub fn closest<'a>(word: &str, from: impl Iterator<Item = &'a str>, max: usize) -> Option<&'a str> {
    let word = word.to_ascii_lowercase();
    let names: Vec<&str> = from.collect();
    if word.len() >= 2
        && let Some(p) = names
            .iter()
            .filter(|n| n.starts_with(&word))
            .min_by_key(|n| n.len())
    {
        return Some(p);
    }
    names
        .into_iter()
        .map(|n| (distance(&word, n), n))
        .filter(|(d, _)| *d <= max)
        .min_by_key(|(d, _)| *d)
        .map(|(_, n)| n)
}

// values

/// What `text` may mean as a value, most likely first: a switch word, JSON,
/// the text itself, a list split on commas and spaces.
fn candidates(text: &str) -> Vec<Value> {
    let text = text.trim();
    let mut out = Vec::new();
    match text.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" => out.push(Value::Bool(true)),
        "off" | "false" | "no" => out.push(Value::Bool(false)),
        _ => {}
    }
    if let Ok(v) = serde_json::from_str::<Value>(text)
        && !out.contains(&v)
    {
        out.push(v);
    }
    out.push(Value::String(text.to_owned()));
    let words: Vec<&str> = text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .collect();
    let list: Vec<Value> = words
        .iter()
        .map(|w| serde_json::from_str(w).unwrap_or_else(|_| Value::String((*w).to_owned())))
        .collect();
    if !list.is_empty() {
        // names like 12345 or true are not numbers or switches in a list
        // of names
        let names: Vec<Value> = words
            .iter()
            .map(|w| Value::String((*w).to_owned()))
            .collect();
        let all_names = list == names;
        out.push(Value::Array(list));
        if !all_names {
            out.push(Value::Array(names));
        }
    }
    out
}

/// Short text for a value.
pub fn show(v: &Value) -> String {
    let text = match v {
        Value::String(s) => format!("{s:?}"),
        Value::Null => "none".to_owned(),
        v => v.to_string(),
    };
    if text.chars().count() > 48 {
        let cut: String = text.chars().take(45).collect();
        format!("{cut}...")
    } else {
        text
    }
}

/// A secret as set or unset, never its value.
fn mask(v: &Value) -> &'static str {
    let empty = match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    };
    if empty { "unset" } else { "set" }
}

fn shown(path: &str, v: &Value) -> String {
    if HIDDEN.contains(&path) {
        "hidden".to_owned()
    } else if kind_of(path, false) == Kind::Secret {
        mask(v).to_owned()
    } else {
        show(v)
    }
}

// changes

/// A change that parsed: the overrides to save and the config to run.
pub struct Change {
    pub over: Overrides,
    pub live: Config,
    pub path: String,
    pub kind: Kind,
    pub shown: String,
}

/// The known setting `path` names, if the admin (or an owner) may change it.
fn settable(path: &str, owner: bool) -> Result<String, String> {
    let path = resolve(path)?;
    match blocked(&path, false, owner) {
        Some(why) => Err(why),
        None if !exists(&path) => Err(format!("no setting {path}")),
        None => Ok(path),
    }
}

/// Why the admin may not set (or `unset`) `path` here, if so. An owner may
/// also set the locked settings and a few secrets, for the next start.
fn blocked(path: &str, unset: bool, owner: bool) -> Option<String> {
    match kind(path) {
        Kind::Secret if owner && OWNER_SECRET.contains(&path) => {}
        Kind::Secret if owner && path == "api.users" => {
            return Some("api.users is set with /pp apiuser".to_owned());
        }
        Kind::Secret if owner && path == WEBHOOKS => {
            return Some("webhooks are set with /pp webhook".to_owned());
        }
        Kind::Secret if path == TASKS => {
            return Some("tasks are set with /pp tasks".to_owned());
        }
        Kind::Secret if unset => return Some(format!("{path} is secret: it is in config.json")),
        Kind::Secret => return Some(format!("{path} is secret: set it in config.json")),
        Kind::Locked => {
            return match path {
                "home" => Some("home is set with /pp home".to_owned()),
                "attach.allow" => Some("attach.allow is set with /pp whitelist".to_owned()),
                "attach.spectator_allow" => {
                    Some("attach.spectator_allow is set with /pp spectator whitelist".to_owned())
                }
                "chambers_file" => Some("chambers_file can only be set in config.json".to_owned()),
                _ if owner => mixed(path).then(|| {
                    format!("{path} is a group of different settings: set them one by one")
                }),
                _ => Some(format!("{path} can only be set in config.json")),
            };
        }
        _ => {}
    }
    if !owner && owner_only(path) {
        return Some(format!("{path} can only be changed by an owner"));
    }
    mixed(path).then(|| format!("{path} is a group of different settings: set them one by one"))
}

/// Whether `path` or a setting inside it is for owners only.
fn owner_only(path: &str) -> bool {
    OWNER_ONLY.iter().any(|r| under(path, r) || under(r, path))
}

/// Whether a task may set `path`: a live setting that anyone may change.
pub fn task_may_set(path: &str) -> bool {
    resolve(path).is_ok_and(|p| {
        !p.is_empty() && matches!(kind(&p), Kind::Live | Kind::Login) && !owner_only(&p)
    })
}

/// Whether `path` is a group whose settings are not all of its own kind.
fn mixed(path: &str) -> bool {
    let Some(v) = lookup(schema(), path) else {
        return false;
    };
    let mut sub = Vec::new();
    collect(v, path, &mut sub);
    let own = kind_of(path, false);
    sub.iter().any(|p| kind_of(p, false) != own)
}

fn plan_checked(
    base: &Base,
    over: &Overrides,
    path: String,
    value: Value,
) -> Result<Change, String> {
    let mut next = over.clone();
    set_override(&mut next, &path, value.clone());
    let live = check(base, &next).map_err(|e| {
        let e = format!("{path}: {e}");
        if kind_of(&path, false) == Kind::Secret || HIDDEN.contains(&path.as_str()) {
            redact(e, &path, &value)
        } else {
            e
        }
    })?;
    Ok(Change {
        over: next,
        live,
        kind: kind(&path),
        shown: shown(&path, &value),
        path,
    })
}

fn contains_secret_leaf(error: &str, value: &Value) -> bool {
    match value {
        Value::String(s) if !s.is_empty() => {
            error.contains(s.as_str()) || error.contains(&format!("{s:?}"))
        }
        Value::Number(n) => error.contains(&n.to_string()),
        Value::Array(items) => items.iter().any(|v| contains_secret_leaf(error, v)),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| (!k.is_empty() && error.contains(k.as_str())) || contains_secret_leaf(error, v)),
        _ => false,
    }
}

/// An error about a secret's value that holds the value says nothing of it.
fn redact(error: String, path: &str, value: &Value) -> String {
    if contains_secret_leaf(&error, value) {
        format!("{path}: that value isn't accepted")
    } else {
        error
    }
}

/// `path` set to `value`, if the result is a good config.
pub fn plan_value(
    base: &Base,
    over: &Overrides,
    path: &str,
    value: Value,
) -> Result<Change, String> {
    plan_checked(base, over, settable(path, false)?, value)
}

/// `path` set to `value` without asking what may be set: for the webhooks
/// and API users, which have commands of their own.
pub fn plan_raw(base: &Base, over: &Overrides, path: &str, value: Value) -> Result<Change, String> {
    plan_checked(base, over, path.to_owned(), value)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Null,
    Bool,
    Number,
    String,
    Array,
    Object,
}

fn class(v: &Value) -> Class {
    match v {
        Value::Null => Class::Null,
        Value::Bool(_) => Class::Bool,
        Value::Number(_) => Class::Number,
        Value::String(_) => Class::String,
        Value::Array(_) => Class::Array,
        Value::Object(_) => Class::Object,
    }
}

/// [`plan_set`], for an owner if `owner`.
pub fn plan_set_as(
    base: &Base,
    over: &Overrides,
    path: &str,
    text: &str,
    owner: bool,
) -> Result<Change, String> {
    let path = settable(path, owner)?;
    let mut first_err = None;
    // the readings that have the setting's type first: their error is the
    // one that says what is wrong with the value
    let want = lookup(schema(), &path).map(class);
    let mut readings = candidates(text);
    readings.sort_by_key(|v| want.is_some_and(|w| w != Class::Null && class(v) != w));
    for value in readings {
        match plan_checked(base, over, path.clone(), value) {
            Ok(change) => return Ok(change),
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    Err(first_err.unwrap_or_else(|| "give a value".to_owned()))
}

/// [`plan_unset`], for an owner if `owner`.
pub fn plan_unset_as(
    base: &Base,
    over: &Overrides,
    path: &str,
    owner: bool,
) -> Result<Option<Change>, String> {
    let path = resolve(path)?;
    if let Some(why) = blocked(&path, true, owner) {
        return Err(why);
    }
    unset_planned(base, over, path)
}

/// `path` back to config.json, whatever its kind.
pub fn plan_unset_raw(base: &Base, over: &Overrides, path: &str) -> Result<Option<Change>, String> {
    unset_planned(base, over, path.to_owned())
}

fn unset_planned(base: &Base, over: &Overrides, path: String) -> Result<Option<Change>, String> {
    let mut next = over.clone();
    if !unset_override(&mut next, &path) {
        return Ok(None);
    }
    let live = check(base, &next).map_err(|e| format!("{path}: {e}"))?;
    Ok(Some(Change {
        over: next,
        live,
        kind: kind(&path),
        shown: String::new(),
        path,
    }))
}

/// Save the change, then make it the bot's.
pub fn commit(state: &State, inner: &mut crate::Guard<'_>, change: Change) -> Result<(), &'static str> {
    let mut next = inner.station.clone();
    next.settings = change.over;
    crate::admin::commit(state, inner, next)?;
    apply(state, inner, change.live);
    Ok(())
}

#[cfg(test)]
fn set(
    state: &State,
    inner: &mut crate::Guard<'_>,
    path: &str,
    text: &str,
) -> Result<(String, String, Kind), String> {
    set_as(state, inner, path, text, false)
}

#[cfg(test)]
fn unset(
    state: &State,
    inner: &mut crate::Guard<'_>,
    path: &str,
) -> Result<(String, Option<Kind>), String> {
    unset_as(state, inner, path, false)
}

/// [`set`], for an owner if `owner`.
pub fn set_as(
    state: &State,
    inner: &mut crate::Guard<'_>,
    path: &str,
    text: &str,
    owner: bool,
) -> Result<(String, String, Kind), String> {
    let change = plan_set_as(&state.base(), &inner.station.settings, path, text, owner)?;
    let (path, shown, kind) = (change.path.clone(), change.shown.clone(), change.kind);
    commit(state, inner, change).map_err(str::to_owned)?;
    println!("setting {path} = {shown}");
    Ok((path, shown, kind))
}

/// Set `path` to a JSON value, whatever it is (the webhooks, API users).
pub fn set_raw(state: &State, inner: &mut crate::Guard<'_>, path: &str, value: Value) -> Result<(), String> {
    let change = plan_raw(&state.base(), &inner.station.settings, path, value)?;
    commit(state, inner, change).map_err(str::to_owned)
}

/// Back to config.json for `path`, whatever it is.
pub fn unset_raw(state: &State, inner: &mut crate::Guard<'_>, path: &str) -> Result<bool, String> {
    let Some(change) = plan_unset_raw(&state.base(), &inner.station.settings, path)? else {
        return Ok(false);
    };
    commit(state, inner, change).map_err(str::to_owned)?;
    Ok(true)
}

/// Set a setting to a JSON value.
pub fn set_value(state: &State, inner: &mut crate::Guard<'_>, path: &str, value: Value) -> Result<(), String> {
    let change = plan_value(&state.base(), &inner.station.settings, path, value)?;
    commit(state, inner, change).map_err(str::to_owned)
}

/// [`unset`], for an owner if `owner`.
pub fn unset_as(
    state: &State,
    inner: &mut crate::Guard<'_>,
    path: &str,
    owner: bool,
) -> Result<(String, Option<Kind>), String> {
    let Some(change) = plan_unset_as(&state.base(), &inner.station.settings, path, owner)? else {
        return Ok((resolve(path)?, None));
    };
    let (path, kind) = (change.path.clone(), change.kind);
    commit(state, inner, change).map_err(str::to_owned)?;
    println!("setting {path} back to config.json");
    Ok((path, Some(kind)))
}

/// Make `live` the bot's config: the shared handle and every copy kept in
/// [`Inner`]. Nothing here waits or takes another lock for long.
pub fn apply(state: &State, inner: &mut Inner, live: Config) {
    let old = state.cfg();
    let live = Arc::new(live);
    // a long wait set under the old values must not outlast them
    if old.session_limit.minutes != live.session_limit.minutes {
        inner.session_warned.clear();
    }
    if old.anti_afk != live.anti_afk {
        inner.next_swing = None;
        inner.afk.reset();
    }
    if old.supplies.barrel != live.supplies.barrel
        || old.supplies.restock_every_s != live.supplies.restock_every_s
    {
        inner.next_restock = None;
        inner.restock_fails = 0;
    }
    inner.chat.clone_from(&live.chat);
    if inner.auto_kill != live.auto_kill {
        inner.auto_kill = live.auto_kill.clone();
        // a mob aimed at may not be a target any more
        inner.attack = Default::default();
    }
    if !live.auto_totem {
        // a swap cut short must not hold auto-kill off
        inner.totem = Default::default();
    }
    inner.base_name = station::parse_name(&live.base_name).ok().flatten();
    inner.queue.set_cap(live.queue_cap);
    inner
        .replies
        .set_cooldown(Duration::from_secs(live.cooldown_s));
    state.players.set_enabled(live.tracks_players());
    state.texts.set(live.reads_queue());
    state.events.set(live.watches_pops());
    if !live.watches_pops() {
        inner.autolog.pop_at = None;
    }
    state.hooks.set_pings(&live.notify.events);
    if old.webhooks != live.webhooks {
        state.hooks.reload(&live.webhooks);
    }
    if !live.tracks_players() {
        inner.forget_players();
        state.players.set_live(false);
    } else if !old.tracks_players() || (!old.visual_range.enabled && live.visual_range.enabled) {
        // those in view already are listed, silently
        inner.reseed = true;
    }
    *state.whitelist.write() = station::Whitelist::from_config(&live);
    if let (Some(handle), Some(attach)) = (&state.attach, &live.attach) {
        handle.set_app_commands(attach.app_commands());
        handle.set_chat_prefix(Some(attach.chat_prefix.clone()));
    }
    crate::guest::sync(state, inner, Some(&*old), &live);
    state.cfg.set(live);
}

// listing

pub struct Entry {
    pub path: String,
    /// The value, a secret as set or unset; a group as its size.
    pub value: String,
    pub kind: Kind,
    /// Set by the admin, not config.json's.
    pub overridden: bool,
    /// An override that waits for a restart.
    pub pending: bool,
    pub group: bool,
}

/// The settings as a tree: the running config, attach from the merged
/// file, webhooks as a count.
pub fn tree(base: &Base, over: &Overrides, cfg: &Config) -> Value {
    let mut t = serde_json::to_value(cfg).unwrap_or_default();
    let mut attach = attach_stub();
    if let Some(raw) = base.file.get("attach") {
        merge(&mut attach, raw);
    }
    if let Some(raw) = pick(&base.boot, "", false).get("attach") {
        merge(&mut attach, raw);
    }
    if let Some(raw) = pick(over, "", true).get("attach") {
        merge(&mut attach, raw);
    }
    if let Some(o) = t.as_object_mut() {
        o.insert("attach".into(), attach);
        o.insert(
            "account".into(),
            json!(if cfg.account.is_empty() { "" } else { "hidden" }),
        );
        o.insert("webhooks".into(), json!(vec!["hidden"; cfg.webhooks.len()]));
        o.insert("tasks".into(), json!(vec!["hidden"; cfg.tasks.len()]));
        if let Some(obf) = o.get_mut("coord_obf").and_then(Value::as_object_mut) {
            obf.insert("offset_x".into(), json!("hidden"));
            obf.insert("offset_z".into(), json!("hidden"));
        }
        if let Some(api) = o.get_mut("api").and_then(Value::as_object_mut) {
            let text = |s: &str| if s.is_empty() { "" } else { "hidden" };
            api.insert("users".into(), json!(vec!["hidden"; cfg.api.users.len()]));
            api.insert(
                "admin_password".into(),
                json!(text(&cfg.api.admin_password)),
            );
            api.insert("peer_password".into(), json!(text(&cfg.api.peer_password)));
        }
    }
    t
}

/// The group names: `general` for the top-level settings, then each group.
pub fn groups(tree: &Value) -> Vec<(String, usize)> {
    let Some(o) = tree.as_object() else {
        return Vec::new();
    };
    let general = o.values().filter(|v| !v.is_object()).count();
    let mut out = vec![("general".to_owned(), general)];
    for (k, v) in o {
        if let Some(sub) = v.as_object().filter(|s| !s.is_empty()) {
            out.push((k.clone(), sub.len()));
        }
    }
    out
}

fn entry(over: &Overrides, boot: &Overrides, path: &str, v: &Value) -> Entry {
    let group =
        v.as_object().is_some_and(|o| !o.is_empty()) && kind_of(path, false) != Kind::Secret;
    let value = if group {
        let n = v.as_object().map_or(0, Map::len);
        format!("{n} settings")
    } else {
        shown(path, v)
    };
    let kind = kind_of(path, false);
    Entry {
        path: path.to_owned(),
        value,
        kind,
        overridden: get_override(over, path).is_some(),
        pending: kind.waits() && get_override(over, path) != get_override(boot, path),
        group,
    }
}

/// The settings in a group (`supplies`, `chat.messages`, or `general`),
/// or the one setting at `path`.
pub fn entries(
    tree: &Value,
    over: &Overrides,
    boot: &Overrides,
    path: &str,
) -> Result<Vec<Entry>, String> {
    let path = normalize(path);
    if path == "general" {
        let Some(o) = tree.as_object() else {
            return Ok(Vec::new());
        };
        return Ok(o
            .iter()
            .filter(|(_, v)| !v.is_object())
            .map(|(k, v)| entry(over, boot, k, v))
            .collect());
    }
    let path = resolve(&path)?;
    // below a secret (an entry of webhooks, a user): hidden whether it
    // exists or not, so the count isn't told
    if SECRET.iter().any(|r| *r != path && under(&path, r)) {
        return Ok(vec![Entry {
            path,
            value: "hidden".to_owned(),
            kind: Kind::Secret,
            overridden: false,
            pending: false,
            group: false,
        }]);
    }
    let v = lookup(tree, &path).ok_or_else(|| format!("no setting {path}"))?;
    match v {
        Value::Object(o) if !o.is_empty() && kind_of(&path, false) != Kind::Secret => Ok(o
            .iter()
            .map(|(k, c)| entry(over, boot, &join(&path, k), c))
            .collect()),
        v => Ok(vec![entry(over, boot, &path, v)]),
    }
}

/// Paths that no group listing has, for tests.
#[cfg(test)]
pub fn leaf_paths() -> std::collections::HashSet<String> {
    all_paths().iter().cloned().collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn base(file: Value) -> Base {
        Base {
            file,
            boot: Map::new(),
        }
    }

    fn over(v: Value) -> Overrides {
        v.as_object().cloned().unwrap_or_default()
    }

    fn set(b: &Base, o: &Overrides, path: &str, text: &str) -> Result<Change, String> {
        plan_set_as(b, o, path, text, false)
    }

    fn plan_unset(b: &Base, o: &Overrides, path: &str) -> Result<Option<Change>, String> {
        plan_unset_as(b, o, path, false)
    }

    fn set_owner(b: &Base, o: &Overrides, path: &str, text: &str) -> Result<Change, String> {
        plan_set_as(b, o, path, text, true)
    }

    #[test]
    fn a_value_is_set_read_and_unset() {
        let b = base(json!({"reach": 3.0}));
        let c = set(&b, &Map::new(), "auto_kill.range", "4.5").unwrap();
        assert_eq!(c.live.auto_kill.range, 4.5);
        assert_eq!(c.kind, Kind::Live);
        assert_eq!(get_override(&c.over, "auto_kill.range"), Some(&json!(4.5)));
        // config.json's other keys stay, and the override wins over its own
        assert_eq!(c.live.reach, 3.0);
        let c = set(&b, &c.over, "reach", "5").unwrap();
        assert_eq!(c.live.reach, 5.0);
        let back = plan_unset(&b, &c.over, "reach").unwrap().unwrap();
        assert_eq!(back.live.reach, 3.0, "config.json's again");
        assert_eq!(back.live.auto_kill.range, 4.5, "the other stays");
        let none = plan_unset(&b, &back.over, "reach").unwrap();
        assert!(none.is_none(), "not overridden");
        // the last override in a group takes the group with it
        let last = plan_unset(&b, &back.over, "auto_kill.range")
            .unwrap()
            .unwrap();
        assert!(last.over.is_empty());
    }

    #[test]
    fn values_are_read_forgivingly() {
        let b = base(json!({}));
        let o = Map::new();
        let get = |path: &str, text: &str| set(&b, &o, path, text).unwrap().live;
        assert!(!get("auto_totem", "off").auto_totem);
        assert!(get("auto_kill.enabled", "on").auto_kill.enabled);
        assert!(get("auto_kill.enabled", "true").auto_kill.enabled);
        assert_eq!(get("base_name", "hogwarts").base_name, "hogwarts");
        assert_eq!(get("base_name", "123").base_name, "123", "a number as text");
        assert_eq!(get("base_name", "\"quoted\"").base_name, "quoted");
        assert_eq!(get("chat.prefix", "!").chat.prefix, "!");
        assert_eq!(
            get("chat.whisper_format", "/w {player} {message}")
                .chat
                .whisper_format,
            "/w {player} {message}"
        );
        let k = get("auto_kill.mobs", "zombie,skeleton").auto_kill;
        assert_eq!(k.mobs, ["zombie", "skeleton"]);
        let k = get("auto_kill.mobs", "[\"spider\"]").auto_kill;
        assert_eq!(k.mobs, ["spider"]);
        assert_eq!(
            get("supplies.barrel", "1 64 -3").supplies.barrel,
            Some(azalea::BlockPos::new(1, 64, -3))
        );
        assert_eq!(get("supplies.barrel", "null").supplies.barrel, None);
        // a short name that only one setting ends with
        assert_eq!(get("eat_below", "10").supplies.eat_below, 10);
        assert_eq!(get("AUTO-KILL.Range", "2").auto_kill.range, 2.0);
    }

    #[test]
    fn a_bad_value_is_refused_and_changes_nothing() {
        let b = base(json!({}));
        let o = over(json!({"reach": 4.0}));
        for (path, text) in [
            ("reach", "99"),
            ("reach", "far"),
            ("max_clicks", "0"),
            ("auto_kill.range", "-1"),
            ("auto_kill.mobs", "notamob"),
            ("view_distance", "1"),
            ("anti_afk.every_s", "0"),
            ("chat.reply_to", "everyone"),
            ("base_name", "two words"),
            ("base_name", "off"),
        ] {
            assert!(set(&b, &o, path, text).is_err(), "{path} {text}");
        }
        let e = set(&b, &o, "reach", "99").err().unwrap();
        assert!(e.contains("reach"), "{e}");
        assert_eq!(o["reach"], json!(4.0), "the old overrides are untouched");
        let e = set(&b, &o, "reech", "3").err().unwrap();
        assert!(e.contains("did you mean reach"), "{e}");
        assert!(set(&b, &o, "supplies.nothing", "1").is_err());
        // two settings end the same: no guess
        let e = set(&b, &o, "enabled", "on").err().unwrap();
        assert!(e.contains("could be"), "{e}");
    }

    #[test]
    fn secrets_are_never_set_shown_or_echoed() {
        let b = base(
            json!({"api": {"enabled": true, "admin_password": "hunter2hunter2"},
                            "webhooks": [{"url": "https://discord.com/api/webhooks/1/tok"}]}),
        );
        let o = Map::new();
        for path in [
            "api.admin_password",
            "api.peer_password",
            "api.users",
            "api",
            "webhooks",
            "webhooks.0.url",
        ] {
            let e = set(&b, &o, path, "x").err().unwrap();
            assert!(e.contains("secret"), "{path}: {e}");
            assert!(plan_unset(&b, &o, path).is_err(), "{path}");
        }
        let cfg = check(&b, &o).unwrap();
        let t = tree(&b, &o, &cfg);
        let text = serde_json::to_string(
            &entries(&t, &o, &o, "api")
                .unwrap()
                .iter()
                .map(|e| (&e.path, &e.value))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        let api = entries(&t, &o, &o, "api").unwrap();
        let value = |p: &str| api.iter().find(|e| e.path == p).unwrap().value.clone();
        assert_eq!(value("api.admin_password"), "set");
        assert_eq!(value("api.peer_password"), "unset");
        assert_eq!(value("api.users"), "unset");
        let hooks = entries(&t, &o, &o, "webhooks").unwrap();
        assert_eq!(hooks[0].value, "set");
        let all = format!("{:?}", groups(&t));
        assert!(!all.contains("tok"));
        // the whole tree: no secret anywhere in a listing
        for g in groups(&t) {
            for e in entries(&t, &o, &o, &g.0).unwrap() {
                assert!(
                    !e.value.contains("hunter2") && !e.value.contains("tok"),
                    "{}",
                    e.path
                );
            }
        }
    }

    #[test]
    fn what_could_cut_the_bot_off_is_locked() {
        let b = base(json!({"server": "a.example"}));
        let o = Map::new();
        for path in [
            "server",
            "auth",
            "auth_cache",
            "api.enabled",
            "api.bind",
            "api.allow_public_bind",
            "attach.bind",
            "attach.client_auth",
            "attach.allow_public_bind",
            "attach.refresh",
            "attach.server_list",
            "attach.server_list.icon",
            "chambers_file",
            "home",
            "attach.allow",
        ] {
            let e = set(&b, &o, path, "x").err().unwrap();
            assert!(
                e.contains("config.json") || e.contains("/pp"),
                "{path}: {e}"
            );
            assert!(plan_unset(&b, &o, path).is_err(), "{path}");
            assert_eq!(kind(path), Kind::Locked, "{path}");
        }
        assert!(
            set(&b, &o, "home", "1 64 1")
                .err()
                .unwrap()
                .contains("/pp home")
        );
        assert!(
            set(&b, &o, "attach.allow", "[]")
                .err()
                .unwrap()
                .contains("/pp whitelist")
        );
        // a spelling that skips the check is the same path
        assert!(set(&b, &o, "Attach..Bind", "x").is_err());
        assert!(set(&b, &o, ".server.", "x").is_err());
        let b = base(json!({"attach": {"bind": "127.0.0.1:25570"}}));
        assert!(set_owner(&b, &o, "attach..commands", "status").is_ok());
        assert!(set(&b, &o, "attach..commands", "status").is_err(), "owners");
        assert_eq!(kind("view_distance"), Kind::Login);
        assert_eq!(kind("attach.commands"), Kind::Live);
        assert_eq!(kind("attach..commands"), Kind::Live);
        assert_eq!(kind("supplies.eat_below"), Kind::Live);
        assert!(set(&b, &o, "chambers_file", "x.json").is_err());
    }

    #[test]
    fn an_old_locked_override_still_applies_at_the_start_only() {
        let b = base(json!({"server": "a.example"}));
        let old = over(json!({"server": "b.example"}));
        // saved by an older version: not at once, but at the start
        assert_eq!(check(&b, &old).unwrap().server, "a.example");
        let next = Base {
            file: b.file.clone(),
            boot: old.clone(),
        };
        assert_eq!(check(&next, &old).unwrap().server, "b.example");
        let c = set(&next, &old, "reach", "3").unwrap();
        assert_eq!(c.live.server, "b.example");
    }

    #[test]
    fn groups_that_mix_kinds_are_refused() {
        let b = base(json!({}));
        let o = Map::new();
        assert!(mixed("attach"));
        assert!(!mixed("auto_kill"));
        assert!(!mixed("attach.commands"));
        for path in ["attach", "api"] {
            assert!(set(&b, &o, path, "{}").is_err(), "{path}");
            assert!(plan_unset(&b, &o, path).is_err(), "{path}");
        }
        // a plain group of live settings may still be unset
        let c = set(&b, &o, "auto_kill.range", "3").unwrap();
        assert!(plan_unset(&b, &c.over, "auto_kill").unwrap().is_some());
    }

    #[test]
    fn secrets_leak_through_no_spelling_of_the_path() {
        let user = "00000000-0000-0000-0000-000000000001";
        let b = base(json!({"account": "me@example.com",
            "api": {"enabled": true, "admin_password": "hunter2hunter2",
                    "users": {user: "userpw12345"}}}));
        let o = Map::new();
        let cfg = check(&b, &o).unwrap();
        let t = tree(&b, &o, &cfg);
        let dump = t.to_string();
        assert!(
            !dump.contains("hunter2") && !dump.contains("userpw"),
            "{dump}"
        );
        for path in [
            "api..admin_password",
            "api.admin_password",
            "API..Admin-Password",
            ".api...admin_password.",
            "api..users",
            "api.users",
            "account",
            "Account.",
        ] {
            assert!(set(&b, &o, path, "hacked").is_err(), "{path}");
            assert!(plan_unset(&b, &o, path).is_err(), "{path}");
            let list = entries(&t, &o, &o, path).unwrap();
            assert_eq!(list.len(), 1, "{path}: one line");
            let text = format!(
                "{:?}",
                list.iter().map(|e| (&e.path, &e.value)).collect::<Vec<_>>()
            );
            assert!(
                !text.contains("hunter2")
                    && !text.contains("userpw")
                    && !text.contains(user)
                    && !text.contains("me@example"),
                "{path}: {text}"
            );
            assert_eq!(list[0].value, "set", "{path}");
        }
        assert_eq!(
            entries(&t, &o, &o, "api..users").unwrap()[0].path,
            "api.users"
        );
        let general = entries(&t, &o, &o, "general").unwrap();
        let account = general.iter().find(|e| e.path == "account").unwrap();
        assert_eq!(
            (account.value.as_str(), account.kind),
            ("set", Kind::Secret)
        );
        // an empty secret reads as unset
        let mut t2 = t.clone();
        t2["api"]["admin_password"] = json!("");
        assert_eq!(
            entries(&t2, &o, &o, "api..admin_password").unwrap()[0].value,
            "unset"
        );
    }

    #[test]
    fn a_wrong_name_gets_a_hint() {
        let b = base(json!({}));
        let o = Map::new();
        let e = set(&b, &o, "eatbelow", "3").err().unwrap();
        assert!(e.contains("did you mean supplies.eat_below"), "{e}");
        let tree = tree(&b, &o, &check(&b, &o).unwrap());
        let e = entries(&tree, &o, &o, "eatbelow").err().unwrap();
        assert!(e.contains("did you mean supplies.eat_below"), "{e}");
    }

    #[test]
    fn attach_shows_its_real_defaults() {
        let stub = attach_stub();
        let mut raw = stub.clone();
        raw["bind"] = json!("127.0.0.1:25570");
        let a: crate::config::AttachConfig = serde_json::from_value(raw).unwrap();
        assert_eq!(
            a.server_list,
            crate::server_list::ServerListConfig::default()
        );
        assert!(!a.allow_public_bind);
        assert!(exists("attach.server_list.icon"));
        assert_eq!(stub["server_list"]["icon"], "head");
    }

    #[test]
    fn the_settings_check_does_not_read_the_icon_file() {
        let b = base(json!({"attach": {"bind": "127.0.0.1:25570",
            "server_list": {"icon": "no_such_icon_file.png"}}}));
        assert!(Config::parse(&b.file.to_string()).is_err());
        assert!(set(&b, &Map::new(), "reach", "3").is_ok());
    }

    #[test]
    fn live_commands_inside_attach_apply_while_the_rest_waits() {
        let user = "00000000-0000-0000-0000-000000000001";
        let file = json!({"attach": {"bind": "127.0.0.1:25570", "allow": [user]}});
        let b = base(file);
        let o = Map::new();
        // the commands and the prefix are for owners: a pilot can't turn the
        // interception of secrets off
        for path in ["attach.commands", "attach.chat_prefix"] {
            let e = set(&b, &o, path, "status").err().unwrap();
            assert!(e.contains("owner"), "{e}");
            assert!(plan_unset(&b, &over(json!({"attach": {"commands": ["x"]}})), path).is_err());
        }
        let c = set_owner(&b, &o, "attach.commands", "status killaura").unwrap();
        assert!(set(&b, &o, "attach.bind", "127.0.0.1:25571").is_err());
        assert_eq!(c.kind, Kind::Live);
        assert_eq!(
            c.live.attach.as_ref().unwrap().commands,
            ["status", "killaura"]
        );
        let a = c.live.attach.as_ref().unwrap();
        assert_eq!(a.bind.port(), 25570);
        assert_eq!(a.commands, ["status", "killaura"]);
        // a name that is no bot command is refused
        assert!(set_owner(&b, &o, "attach.commands", "warp").is_err());
        assert!(set_owner(&b, &o, "attach.chat_prefix", "a b").is_err());
        assert!(set_owner(&b, &o, "attach.chat_prefix", "/").is_err());
        assert_eq!(
            set_owner(&b, &o, "attach.chat_prefix", "$")
                .unwrap()
                .live
                .attach
                .unwrap()
                .chat_prefix,
            "$"
        );
    }

    #[test]
    fn listing_marks_what_the_admin_changed() {
        let b = base(json!({}));
        let o = set(&b, &Map::new(), "supplies.eat_below", "10")
            .unwrap()
            .over;
        let cfg = check(&b, &o).unwrap();
        let t = tree(&b, &o, &cfg);
        let list = entries(&t, &o, &Map::new(), "supplies").unwrap();
        let eat = list
            .iter()
            .find(|e| e.path == "supplies.eat_below")
            .unwrap();
        assert_eq!(eat.value, "10");
        assert!(eat.overridden);
        assert!(
            !list
                .iter()
                .find(|e| e.path == "supplies.keep_food")
                .unwrap()
                .overridden
        );
        let names: Vec<_> = groups(&t).into_iter().map(|g| g.0).collect();
        for g in ["general", "supplies", "chat", "auto_kill", "attach", "api"] {
            assert!(names.contains(&g.to_owned()), "{g} in {names:?}");
        }
        let one = entries(&t, &o, &Map::new(), "reach").unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].value, "4.5");
        let chat = entries(&t, &o, &Map::new(), "chat").unwrap();
        assert!(chat.iter().any(|e| e.group && e.path == "chat.messages"));
        // every setting in the schema can be read
        for p in leaf_paths() {
            assert!(entries(&t, &o, &Map::new(), &p).is_ok(), "{p}");
        }
    }

    #[test]
    fn visual_range_settings() {
        let b = base(json!({}));
        let o = Map::new();
        let get = |path: &str, text: &str| set(&b, &o, path, text).unwrap().live.visual_range;
        assert!(get("visual_range.enabled", "on").enabled);
        assert!(!get("visual_range.enter", "off").enter);
        assert_eq!(get("visual_range.cooldown_s", "5").cooldown_s, 5);
        assert_eq!(
            get("visual_range.ignore", "Steve, Alex").ignore,
            ["Steve", "Alex"]
        );
        // the old list is part of the top-level one
        let both = set(&b, &o, "visual_range.ignore", "Steve").unwrap().live;
        assert_eq!(both.ignore, ["Steve"]);
        assert!(set(&b, &o, "visual_range.ignore", "bad name!").is_err());
        assert!(set(&b, &o, "visual_range.cooldown_s", "-1").is_err());
        assert_eq!(kind("visual_range.enabled"), Kind::Live);
    }

    #[test]
    fn auto_disconnect_settings() {
        use crate::autolog::Reconnect;
        let b = base(json!({}));
        let o = Map::new();
        let get = |path: &str, text: &str| set(&b, &o, path, text).unwrap().live;
        assert!(get("auto_disconnect.enabled", "on").auto_disconnect.enabled);
        assert_eq!(
            get("auto_disconnect.health_below", "8")
                .auto_disconnect
                .health_below,
            8
        );
        assert_eq!(
            get("auto_disconnect.min_totems", "0")
                .auto_disconnect
                .min_totems,
            0
        );
        assert_eq!(
            get("auto_disconnect.reconnect", "never")
                .auto_disconnect
                .reconnect,
            Reconnect::Never
        );
        assert_eq!(
            get("auto_disconnect.reconnect", "600")
                .auto_disconnect
                .reconnect,
            Reconnect::After(600)
        );
        assert_eq!(get("friends", "Steve, Alex").friends, ["Steve", "Alex"]);
        for (path, bad) in [
            ("auto_disconnect.health_below", "0"),
            ("auto_disconnect.health_below", "21"),
            ("auto_disconnect.reconnect", "0"),
            ("auto_disconnect.reconnect", "soon"),
            ("friends", "bad name!"),
        ] {
            assert!(set(&b, &o, path, bad).is_err(), "{path} {bad}");
        }
        assert_eq!(kind("auto_disconnect.thunder"), Kind::Live);
        assert_eq!(kind("friends"), Kind::Live);
    }

    #[test]
    fn closest_names() {
        let names = ["status", "killaura", "settings", "whitelist"];
        assert_eq!(closest("stats", names.into_iter(), 2), Some("status"));
        assert_eq!(closest("kill", names.into_iter(), 2), Some("killaura"));
        assert_eq!(closest("set", names.into_iter(), 2), Some("settings"));
        assert_eq!(closest("zzzzzz", names.into_iter(), 2), None);
    }

    #[test]
    fn override_paths() {
        let mut o = Map::new();
        set_override(&mut o, "a.b.c", json!(1));
        set_override(&mut o, "a.d", json!(2));
        assert_eq!(get_override(&o, "a.b.c"), Some(&json!(1)));
        assert_eq!(get_override(&o, "a.x"), None);
        assert!(unset_override(&mut o, "a.b.c"));
        assert!(
            !o["a"].as_object().unwrap().contains_key("b"),
            "empty group pruned"
        );
        assert!(unset_override(&mut o, "a"));
        assert!(o.is_empty());
        // a value in the way is replaced
        set_override(&mut o, "x", json!(1));
        set_override(&mut o, "x.y", json!(2));
        assert_eq!(get_override(&o, "x.y"), Some(&json!(2)));
    }

    /// A state whose files are in a folder of its own.
    pub(crate) fn state_in(name: &str, file: Value) -> (State, crate::Guard<'static>, String) {
        let dir =
            std::env::temp_dir().join(format!("pp_settings_test_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let chambers = dir.join("chambers.json").to_string_lossy().into_owned();
        let dir = dir.to_string_lossy().into_owned();
        let mut file = file;
        file["chambers_file"] = json!(chambers);
        let b = Base {
            file,
            boot: Map::new(),
        };
        let cfg = check(&b, &Map::new()).unwrap();
        let state = State {
            cfg: crate::config::Live::new(cfg),
            base: Arc::new(parking_lot::RwLock::new(Arc::new(b))),
            ..Default::default()
        };
        // leaked: the guard outlives the test's own scope rules
        let inner: &'static parking_lot::Mutex<Inner> = Box::leak(Box::default());
        (state, inner.lock(), dir)
    }

    fn secret_file() -> Value {
        json!({
            "account": "someone@example.com",
            "api": {"enabled": true, "admin_password": "hunter2hunter2"},
            "webhooks": [{"url": "https://discord.com/api/webhooks/1/tok"}],
        })
    }

    #[test]
    fn a_wrong_value_is_told_by_its_meaning_and_never_by_a_position() {
        let b = base(secret_file());
        let o = Map::new();
        for (path, text, said) in [
            ("visual_range.ignore", "bad!", "not a player name"),
            ("auto_kill.mobs", "notamob", "not an entity id"),
            ("anti_afk.every_s", "x", "every_s"),
            ("auto_kill.range", "x", "range"),
            ("whitelist", "1", "whitelist"),
        ] {
            let e = set(&b, &o, path, text).err().unwrap();
            assert!(e.contains(said), "{path}: {e}");
            assert!(
                !e.contains("line 1") && !e.contains("column"),
                "{path}: {e}"
            );
        }
        let e = set(&b, &o, "attach.commands", "warp").err().unwrap();
        assert!(!e.contains("column"), "{e}");
        // names that read as numbers or switches are names in a list
        let c = set(&b, &o, "visual_range.ignore", "12345").unwrap();
        assert_eq!(c.live.visual_range.ignore, ["12345"]);
        let c = set(&b, &o, "visual_range.ignore", "Steve,true null").unwrap();
        assert_eq!(c.live.visual_range.ignore, ["Steve", "true", "null"]);
        let c = set(&b, &o, "visual_range.ignore", r#"["a", "b"]"#).unwrap();
        assert_eq!(c.live.visual_range.ignore, ["a", "b"]);
    }

    #[test]
    fn the_account_is_never_written_out_or_shown() {
        let b = base(secret_file());
        let o = Map::new();
        let cfg = check(&b, &o).unwrap();
        assert_eq!(cfg.account, "someone@example.com");
        assert!(!serde_json::to_string(&cfg).unwrap().contains("someone"));
        let t = tree(&b, &o, &cfg);
        assert_eq!(t["account"], "hidden");
        let e = entries(&t, &o, &o, "account").unwrap();
        assert_eq!(e[0].value, "set");
        assert!(
            set(&b, &o, "account", "x")
                .err()
                .unwrap()
                .contains("secret")
        );
    }

    #[test]
    fn below_a_secret_nothing_tells_what_exists() {
        let b = base(
            json!({"api": {"enabled": true, "users": {"00000000-0000-0000-0000-000000000001": "pw"},
                           "admin_password": "hunter2hunter2"},
                   "webhooks": [{"url": "https://discord.com/api/webhooks/1/tok"}]}),
        );
        let o = Map::new();
        let t = tree(&b, &o, &check(&b, &o).unwrap());
        for path in [
            "api.users.0",
            "api.users.9",
            "webhooks.0",
            "webhooks.7",
            "webhooks.0.url",
        ] {
            let e = entries(&t, &o, &o, path).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(e.len(), 1, "{path}");
            assert_eq!((e[0].value.as_str(), e[0].kind), ("hidden", Kind::Secret));
        }
    }

    #[test]
    fn unset_says_when_a_setting_applies() {
        let (state, mut inner, dir) = state_in("unset_kind", json!({"view_distance": 4}));
        super::set(&state, &mut inner, "view_distance", "8").unwrap();
        let (path, kind) = unset(&state, &mut inner, "view_distance").unwrap();
        assert_eq!((path.as_str(), kind), ("view_distance", Some(Kind::Login)));
        assert_eq!(state.cfg().view_distance, 4);
        super::set(&state, &mut inner, "reach", "3").unwrap();
        assert_eq!(
            unset(&state, &mut inner, "reach").unwrap().1,
            Some(Kind::Live)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_alerts_on_reads_the_queue_and_lists_who_is_in_view() {
        let (state, mut inner, dir) = state_in("alerts_on", json!({}));
        assert!(!state.texts.get() && !inner.reseed);
        super::set(&state, &mut inner, "visual_range.enabled", "on").unwrap();
        assert!(state.texts.get(), "the queue must be known");
        assert!(inner.reseed, "players in view now are listed");
        inner.reseed = false;
        super::set(&state, &mut inner, "visual_range.cooldown_s", "30").unwrap();
        assert!(!inner.reseed, "only when it begins");
        super::set(&state, &mut inner, "visual_range.enabled", "off").unwrap();
        assert!(!state.texts.get());
        // the autolog tracks players too: switching alerts on lists them again
        super::set(&state, &mut inner, "auto_disconnect.enabled", "on").unwrap();
        assert!(state.texts.get() && inner.reseed);
        inner.reseed = false;
        super::set(&state, &mut inner, "visual_range.enabled", "on").unwrap();
        assert!(inner.reseed, "their verdicts change");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turning_auto_totem_off_ends_a_swap() {
        let (state, mut inner, dir) = state_in("totem", json!({}));
        inner.totem.start_swap();
        assert!(inner.totem.swapping());
        super::set(&state, &mut inner, "auto_kill.range", "3").unwrap();
        assert!(inner.totem.swapping(), "left alone while it is on");
        super::set(&state, &mut inner, "auto_totem", "off").unwrap();
        assert!(!inner.totem.swapping());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_interval_clears_its_wait() {
        let (state, mut inner, dir) = state_in("waits", json!({}));
        let later = std::time::Instant::now() + Duration::from_secs(3600);
        inner.next_swing = Some(later);
        inner.next_restock = Some(later);
        inner.restock_fails = 5;
        super::set(&state, &mut inner, "reach", "3").unwrap();
        assert!(inner.next_swing.is_some() && inner.next_restock.is_some());
        super::set(&state, &mut inner, "anti_afk.every_s", "30").unwrap();
        assert!(inner.next_swing.is_none());
        assert!(inner.next_restock.is_some(), "the other stays");
        super::set(&state, &mut inner, "supplies.barrel", "1 64 1").unwrap();
        assert!(inner.next_restock.is_none());
        assert_eq!(inner.restock_fails, 0);
        inner.next_restock = Some(later);
        inner.restock_fails = 2;
        super::set(&state, &mut inner, "supplies.restock_every_s", "100").unwrap();
        assert!(inner.next_restock.is_none() && inner.restock_fails == 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_change_is_saved_then_reaches_the_running_bot() {
        let (state, mut inner, dir) = state_in("apply", json!({"supplies": {"eat_below": 12}}));
        let chambers = std::path::PathBuf::from(format!("{dir}/chambers.json"));
        let (path, shown, kind) =
            super::set(&state, &mut inner, "auto_kill.enabled", "on").unwrap();
        assert_eq!(
            (path.as_str(), shown.as_str(), kind),
            ("auto_kill.enabled", "true", Kind::Live)
        );
        assert!(state.cfg().auto_kill.enabled);
        assert!(inner.auto_kill.enabled, "the copy the idle tick reads");
        super::set(&state, &mut inner, "base_name", "hq").unwrap();
        assert_eq!(inner.base_name.as_deref(), Some("hq"));
        super::set(&state, &mut inner, "chat.prefix", "!").unwrap();
        assert_eq!(inner.chat.prefix, "!");
        let user = "00000000-0000-0000-0000-000000000001";
        super::set(&state, &mut inner, "whitelist", user).unwrap();
        assert!(!state.whitelist.read().allows(uuid::Uuid::from_u128(2)));
        assert!(state.whitelist.read().allows(uuid::Uuid::from_u128(1)));
        // saved, in the file's own shape
        let saved = crate::station::Station::load(&chambers).unwrap();
        assert_eq!(saved.settings, inner.station.settings);
        assert_eq!(
            get_override(&saved.settings, "chat.prefix"),
            Some(&json!("!"))
        );
        // a refused change touches nothing
        let before = (state.cfg().reach, inner.station.settings.clone());
        assert!(super::set(&state, &mut inner, "reach", "99").is_err());
        assert!(super::set(&state, &mut inner, "api.admin_password", "x").is_err());
        assert_eq!((state.cfg().reach, inner.station.settings.clone()), before);
        assert_eq!(
            crate::station::Station::load(&chambers).unwrap().settings,
            before.1
        );
        // locked: refused, nothing saved
        assert!(super::set(&state, &mut inner, "server", "other.example").is_err());
        assert_eq!(state.cfg().server, "localhost");
        assert_eq!(
            get_override(
                &crate::station::Station::load(&chambers).unwrap().settings,
                "server"
            ),
            None
        );
        // and back to config.json's value
        let (_, changed) = unset(&state, &mut inner, "eat_below").unwrap();
        assert_eq!(changed, None, "never changed");
        super::set(&state, &mut inner, "supplies.eat_below", "5").unwrap();
        assert_eq!(state.cfg().supplies.eat_below, 5);
        assert_eq!(
            unset(&state, &mut inner, "supplies.eat_below").unwrap(),
            ("supplies.eat_below".to_owned(), Some(Kind::Live))
        );
        assert_eq!(state.cfg().supplies.eat_below, 12, "config.json's");
        // the base name goes the same way (the API's)
        assert_eq!(
            crate::set_base_name(&state, &mut inner, "off").unwrap(),
            None
        );
        assert_eq!(inner.base_name, None);
        assert_eq!(state.cfg().base_name, "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zenith_options_are_settings() {
        use crate::{
            idle::{Priority, WeaponMaterial, WeaponType},
            supplies::FoodMode,
            webhook::Kind as Hook,
        };
        let b = base(json!({}));
        let o = Map::new();
        let get = |path: &str, text: &str| set(&b, &o, path, text).unwrap().live;
        let c = get("auto_kill.attack_delay_ticks", "5");
        assert_eq!(c.auto_kill.attack_delay_ticks, 5);
        assert!(
            get("auto_kill.target_players", "on")
                .auto_kill
                .target_players
        );
        assert!(
            !get("auto_kill.target_hostile", "off")
                .auto_kill
                .target_hostile
        );
        assert!(
            get("auto_kill.target_neutral", "on")
                .auto_kill
                .target_neutral
        );
        assert!(
            !get("auto_kill.only_aggressive", "off")
                .auto_kill
                .only_aggressive
        );
        assert!(
            !get("auto_kill.weapon_switch", "off")
                .auto_kill
                .weapon_switch
        );
        assert!(!get("auto_kill.raycast", "off").auto_kill.raycast);
        let k = get("auto_kill.weapon_type", "axe").auto_kill;
        assert_eq!(k.weapon_type, WeaponType::Axe);
        let k = get("auto_kill.weapon_material", "netherite").auto_kill;
        assert_eq!(k.weapon_material, WeaponMaterial::Netherite);
        assert_eq!(
            get("auto_kill.priority", "none").auto_kill.priority,
            Priority::None
        );
        assert!(set(&b, &o, "auto_kill.weapon_type", "bow").is_err());
        assert!(set(&b, &o, "auto_kill.weapon_material", "gold").is_err());
        assert!(set(&b, &o, "auto_kill.priority", "weakest").is_err());
        assert!(set(&b, &o, "auto_kill.attack_delay_ticks", "201").is_err());
        assert!(set(&b, &o, "auto_kill.mobs", "zombie, player").is_err());
        // supplies
        let s = get("supplies.eat_health", "12").supplies;
        assert_eq!(s.eat_health, 12);
        assert!(get("supplies.eat_warning", "on").supplies.eat_warning);
        assert!(get("supplies.unsafe_food", "on").supplies.unsafe_food);
        let s = get("supplies.food_mode", "blacklist").supplies;
        assert_eq!(s.food_mode, FoodMode::Blacklist);
        let s = get("supplies.food_list", "cooked_beef,bread").supplies;
        assert_eq!(s.food_list, ["cooked_beef", "bread"]);
        assert!(set(&b, &o, "supplies.eat_health", "21").is_err());
        assert!(set(&b, &o, "supplies.food_list", "cooked_beff").is_err());
        assert!(set(&b, &o, "supplies.food_mode", "some").is_err());
        // totem
        assert_eq!(get("totem.health", "8").totem.health, 8);
        assert!(get("totem.pop_alert", "on").totem.pop_alert);
        assert!(get("totem.no_totems_alert", "on").totem.no_totems_alert);
        assert!(set(&b, &o, "totem.health", "21").is_err());
        // anti afk
        let a = get("anti_afk.rotate", "on").anti_afk;
        assert!(a.rotate && a.swing && a.enabled, "the swing stays");
        assert_eq!(get("anti_afk.walk_ticks", "100").anti_afk.walk_ticks, 100);
        assert!(!get("anti_afk.safe_walk", "off").anti_afk.safe_walk);
        assert!(get("anti_afk.only_in_liquid", "on").anti_afk.only_in_liquid);
        assert!(!get("anti_afk.swing", "off").anti_afk.swing);
        assert!(set(&b, &o, "anti_afk.jump_ticks", "5").is_err());
        assert!(set(&b, &o, "anti_afk.sneak_ticks", "99999999").is_err());
        // the rest
        assert!(get("auto_armor", "on").auto_armor);
        let r = get("auto_respawn.delay_ms", "1500").auto_respawn;
        assert_eq!((r.enabled, r.delay_ms), (true, 1500));
        assert!(!get("auto_respawn.enabled", "off").auto_respawn.enabled);
        assert!(set(&b, &o, "auto_respawn.delay_ms", "60001").is_err());
        let r = get("auto_reconnect.max_attempts", "3").auto_reconnect;
        assert_eq!((r.delay_s, r.max_attempts), (5, 3));
        assert_eq!(
            get("auto_reconnect.delay_s", "30").auto_reconnect.delay_s,
            30
        );
        assert!(set(&b, &o, "auto_reconnect.delay_s", "0").is_err());
        let n = get("notify.events", "death, totem_pop").notify;
        assert_eq!(n.events, [Hook::Death, Hook::TotemPop]);
        assert!(set(&b, &o, "notify.events", "everyone").is_err());
        for p in [
            "auto_kill.raycast",
            "supplies.food_list",
            "totem.health",
            "anti_afk.walk",
            "auto_armor",
            "auto_respawn",
            "auto_reconnect",
            "notify.events",
        ] {
            assert_eq!(kind(p), Kind::Live, "{p}");
        }
        // config.json takes the same keys, and a typo is refused
        let file = json!({"auto_kill": {"target_players": true}, "totem": {"health": 6},
            "notify": {"events": ["death"]}, "anti_afk": {"jump": true}});
        let c = check(&base(file), &Map::new()).unwrap();
        assert!(c.auto_kill.target_players && c.totem.health == 6 && c.anti_afk.jump);
        assert!(check(&base(json!({"totem": {"helth": 6}})), &Map::new()).is_err());
    }

    #[test]
    fn new_options_reach_the_running_bot() {
        let (state, mut inner, dir) = state_in("zenith_apply", json!({}));
        // a changed anti-AFK option starts its clocks over
        inner.afk.due(&state.cfg().anti_afk, 0, || 0);
        super::set(&state, &mut inner, "anti_afk.rotate", "on").unwrap();
        assert_eq!(
            inner.afk.due(&state.cfg().anti_afk, 1, || 0),
            crate::idle::Afk::default()
        );
        // pop alerts need the packets that count them
        assert!(!state.events.get());
        super::set(&state, &mut inner, "totem.pop_alert", "on").unwrap();
        assert!(state.events.get());
        super::set(&state, &mut inner, "totem.pop_alert", "off").unwrap();
        assert!(!state.events.get());
        inner.autolog.popped(0);
        super::set(&state, &mut inner, "totem.no_totems_alert", "on").unwrap();
        assert!(inner.autolog.pop_at.is_some());
        super::set(&state, &mut inner, "totem.no_totems_alert", "off").unwrap();
        assert!(inner.autolog.pop_at.is_none(), "nothing to count any more");
        // the kill aura's copy follows
        super::set(&state, &mut inner, "auto_kill.target_players", "on").unwrap();
        assert!(inner.auto_kill.target_players);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn owner_file() -> Value {
        json!({
            "server": "a.example",
            "account": "me@example.com",
            "attach": {"bind": "127.0.0.1:25570"},
            "api": {"enabled": true, "bind": "127.0.0.1:8095", "admin_password": "hunter2hunter2"},
        })
    }

    #[test]
    fn owners_set_the_locked_settings_for_the_next_start_only() {
        let b = base(owner_file());
        let o = Map::new();
        let running = check(&b, &o).unwrap();
        for (path, text) in [
            ("server", "b.example"),
            ("auth", "microsoft"),
            ("auth_cache", "other.json"),
            ("api.bind", "127.0.0.1:9000"),
            ("api.allow_public_bind", "true"),
            ("attach.bind", "127.0.0.1:25571"),
            ("attach.client_auth", "offline"),
            ("attach.refresh", "off"),
            ("attach.allow_public_bind", "true"),
            ("account", "other@example.com"),
            ("api.admin_password", "another-long-password"),
        ] {
            let pilot = plan_set_as(&b, &o, path, text, false).err().unwrap();
            assert!(!pilot.contains(text), "{path}: {pilot}");
            let c = plan_set_as(&b, &o, path, text, true).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert!(c.kind.waits(), "{path}");
            // the running config keeps what it started with
            assert_eq!(c.live.server, running.server, "{path}");
            assert_eq!(c.live.auth, running.auth, "{path}");
            assert_eq!(c.live.api.bind, running.api.bind, "{path}");
            assert_eq!(
                c.live.attach.as_ref().map(|a| a.bind),
                running.attach.as_ref().map(|a| a.bind),
                "{path}"
            );
            assert_eq!(c.live.account, running.account, "{path}");
            assert_eq!(
                c.live.api.admin_password, running.api.admin_password,
                "{path}"
            );
            // and it is kept for the start
            let next = Base {
                file: b.file.clone(),
                boot: c.over.clone(),
            };
            let started = check(&next, &c.over).unwrap();
            let again = plan_set_as(&next, &c.over, path, text, true).unwrap();
            assert_eq!(started.server == "b.example", path == "server", "{path}");
            assert_eq!(again.kind, c.kind);
            // back to config.json by an owner
            let back = plan_unset_as(&b, &c.over, path, true).unwrap().unwrap();
            assert!(back.over.is_empty(), "{path}");
            assert!(plan_unset_as(&b, &c.over, path, false).is_err(), "{path}");
        }
        let c = plan_set_as(&b, &o, "server", "b.example", true).unwrap();
        let next = Base {
            file: b.file.clone(),
            boot: c.over.clone(),
        };
        assert_eq!(check(&next, &c.over).unwrap().server, "b.example");
        let c = plan_set_as(&b, &o, "attach.bind", "127.0.0.1:25571", true).unwrap();
        let next = Base {
            file: b.file.clone(),
            boot: c.over.clone(),
        };
        let bind = check(&next, &c.over)
            .unwrap()
            .attach
            .map(|a| a.bind.to_string());
        assert_eq!(bind.as_deref(), Some("127.0.0.1:25571"));
        // a bad value is refused for an owner as for anyone
        assert!(plan_set_as(&b, &o, "server", "", true).is_err());
        assert!(plan_set_as(&b, &o, "attach.bind", "nowhere", true).is_err());
        assert!(plan_set_as(&b, &o, "api.bind", "8.8.8.8:80", true).is_err());
    }

    #[test]
    fn what_stays_out_of_an_owners_reach() {
        let b = base(owner_file());
        let o = Map::new();
        for (path, said) in [
            ("chambers_file", "config.json"),
            ("home", "/pp home"),
            ("attach.allow", "/pp whitelist"),
            ("api.users", "/pp apiuser"),
            ("webhooks", "/pp webhook"),
            ("api", "secret"),
            ("attach", "group"),
        ] {
            let e = plan_set_as(&b, &o, path, "x", true).err().unwrap();
            assert!(e.contains(said), "{path}: {e}");
        }
        assert!(plan_unset_as(&b, &o, "chambers_file", true).is_err());
        assert!(plan_unset_as(&b, &o, "api.users", true).is_err());
    }

    #[test]
    fn a_secret_is_never_echoed_to_an_owner() {
        let b = base(owner_file());
        let o = Map::new();
        let pw = "brand-new-secret-pw";
        for path in ["api.admin_password", "account"] {
            let c = plan_set_as(&b, &o, path, pw, true).unwrap();
            assert_eq!(c.shown, "set", "{path}");
            assert_eq!(c.kind, Kind::Secret);
        }
        // an error that holds the value says nothing of it
        let e = redact(
            "api.admin_password: bad value brand-new-secret-pw".to_owned(),
            "api.admin_password",
            &json!(pw),
        );
        assert!(!e.contains(pw), "{e}");
        let e = redact(
            "api.admin_password: too short".to_owned(),
            "api.admin_password",
            &json!(pw),
        );
        assert_eq!(e, "api.admin_password: too short", "other errors stay");
        // peer_password has a rule of its own: the refusal doesn't hold it
        let b = base(
            json!({"api": {"enabled": true, "bind": "127.0.0.1:8095", "admin_password": "x",
            "peer_bind": "100.64.0.1:8096"}}),
        );
        let e = plan_set_as(&b, &o, "api.peer_password", "short", true)
            .err()
            .unwrap();
        assert!(!e.contains("short\""), "{e}");
        assert!(e.contains("16"), "{e}");
        // an old listing: the tree shows only set or unset
        let c = plan_set_as(&base(owner_file()), &o, "api.admin_password", pw, true).unwrap();
        let t = tree(&base(owner_file()), &c.over, &c.live);
        assert!(!t.to_string().contains(pw));
    }

    #[test]
    fn an_override_of_the_api_users_replaces_the_whole_map() {
        let a = "00000000-0000-0000-0000-00000000000a";
        let b2 = "00000000-0000-0000-0000-00000000000b";
        let mut file =
            json!({"api": {"enabled": true, "users": {a: "passwordA12345", b2: "passwordB12345"}}});
        // user a was removed: the override holds b alone
        merge(
            &mut file,
            &json!({"api": {"users": {b2: "passwordB12345"}, "enabled": true}}),
        );
        let users = file["api"]["users"].as_object().unwrap();
        assert_eq!(users.len(), 1, "{users:?}");
        assert!(users.contains_key(b2) && !users.contains_key(a));
        // the rest of api still merges key by key
        let mut file = json!({"api": {"bind": "127.0.0.1:1", "users": {a: "x"}}});
        merge(&mut file, &json!({"api": {"enabled": true}}));
        assert_eq!(file["api"]["bind"], "127.0.0.1:1");
        assert_eq!(file["api"]["users"][a], "x");
    }

    #[test]
    fn a_task_cannot_set_what_a_pilot_may_not() {
        for ok in [
            "reach",
            "auto_kill.range",
            "supplies.eat_below",
            "view_distance",
        ] {
            assert!(task_may_set(ok), "{ok}");
        }
        for bad in [
            "account",
            "tasks",
            "webhooks",
            "api",
            "api.users",
            "server",
            "attach",
            "attach.allow",
            "attach.commands",
            "attach.chat_prefix",
            "coord_obf",
            "coord_obf.mode",
            "action_limiter",
            "chat_history",
            "spectators",
            "spectators.enabled",
            "no_such_setting",
            "",
        ] {
            assert!(!task_may_set(bad), "{bad}");
        }
        // a pilot can't switch the spectator rules on through their group
        let b = base(json!({}));
        assert!(set(&b, &Map::new(), "spectators", r#"{"enabled": true}"#).is_err());
        assert!(set_owner(&b, &Map::new(), "spectators.enabled", "true").is_ok());
    }

    fn boot_files(name: &str, station: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("pp_boot_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let chambers = dir.join("chambers.json");
        std::fs::write(dir.join("station.json"), station).unwrap();
        (dir, chambers)
    }

    #[test]
    fn a_bad_setting_in_station_json_does_not_stop_the_start() {
        let station = r#"{"settings": {"auth_cache": "station.json", "reach": 4.0},
            "owners": ["00000000-0000-0000-0000-000000000001"]}"#;
        let (dir, chambers) = boot_files("bad", station);
        let mut st = station::Station::load(&chambers).unwrap();
        let file = json!({"reach": 3.0, "auto_kill": {"enabled": false}});
        let (base, cfg) = boot(file, &mut st, &chambers).unwrap();
        // config.json alone runs; the overrides are gone from memory and file
        assert!(base.boot.is_empty() && st.settings.is_empty());
        assert!((cfg.reach - 3.0).abs() < 1e-9);
        let saved = station::Station::load(&chambers).unwrap();
        assert!(saved.settings.is_empty(), "rewritten without them");
        assert_eq!(saved.owners, st.owners, "the rest of the file is kept");
        // the old file is kept
        let kept: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("station.json.bad-")
            })
            .collect();
        assert_eq!(kept.len(), 1);
        let copy = std::fs::read_to_string(kept[0].path()).unwrap();
        assert!(copy.contains("auth_cache") && copy.contains("reach"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn good_settings_start_as_they_were_and_a_bad_config_json_still_stops() {
        let (dir, chambers) = boot_files("good", r#"{"settings": {"reach": 4.0}}"#);
        let mut st = station::Station::load(&chambers).unwrap();
        let (base, cfg) = boot(json!({}), &mut st, &chambers).unwrap();
        assert!((cfg.reach - 4.0).abs() < 1e-9 && base.boot.len() == 1);
        assert!(!dir.join("station.json.bad-0").exists());
        // config.json itself bad: nothing to start from
        let mut st = station::Station::default();
        assert!(boot(json!({"reach": "far"}), &mut st, &chambers).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn an_unknown_setting_in_station_json_stops_the_start() {
        let station = r#"{"settings": {"reach": 4.0, "auto_kill": {"rangee": 3}}}"#;
        let (dir, chambers) = boot_files("unknown", station);
        let mut st = station::Station::load(&chambers).unwrap();
        let e = boot(json!({}), &mut st, &chambers).err().unwrap();
        assert!(e.contains("rangee") && e.contains("station.json"), "{e}");
        // nothing was rewritten or moved
        assert!(!st.settings.is_empty());
        assert!(!dir.join("station.json.bad-0").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_wrong_typed_value_is_never_echoed() {
        let b = base(json!({}));
        let o = Map::new();
        let e = plan_raw(&b, &o, "reach", json!("tok3n-secret-value")).err().unwrap();
        assert!(!e.contains("tok3n"), "{e}");
        assert!(e.contains("reach") || e.contains("expected"), "{e}");
        let e = plan_raw(&b, &o, "auth", json!("tok3n-secret-value")).err().unwrap();
        assert!(!e.contains("tok3n"), "{e}");
        let e = plan_raw(&b, &o, "friends", json!(["tok3n secret!"])).err().unwrap();
        assert!(!e.contains("tok3n"), "{e}");
    }

    #[test]
    fn scrub_keeps_the_key_and_the_type() {
        use crate::config::scrub;
        assert_eq!(
            scrub("invalid type: string \"abc, expected 5\", expected f64"),
            "wrong type, expected f64"
        );
        assert_eq!(
            scrub("invalid value: integer `99`, expected u8 at line 1 column 9"),
            "invalid value, expected u8 at line 1 column 9"
        );
        assert_eq!(
            scrub("unknown variant `hunter2`, expected `online` or `offline`"),
            "unknown value, expected `online` or `offline`"
        );
        assert_eq!(
            scrub("unknown field `rangee`, expected one of `range`"),
            "unknown field `rangee`, expected one of `range`"
        );
    }

    #[test]
    fn non_object_base_file_is_rejected() {
        for bad in [json!(null), json!([]), json!(42), json!("x")] {
            assert!(check(&base(bad), &Map::new()).is_err());
        }
    }

    #[test]
    fn tasks_are_skipped_from_cfg_json_and_hidden_in_entries() {
        let mut cfg = Config::default();
        cfg.tasks = serde_json::from_str(
            r#"[{"when": {"kind": "interval", "every_s": 60}, "command": "say secret-cmd"}]"#,
        )
        .unwrap();
        let dumped = serde_json::to_string(&cfg).unwrap();
        assert!(!dumped.contains("secret-cmd"), "{dumped}");
        let b = base(json!({}));
        let o = Map::new();
        let t = tree(&b, &o, &cfg);
        let e = entries(&t, &o, &o, "tasks.0").unwrap();
        assert_eq!(e[0].value, "hidden");
        assert_eq!(e[0].kind, Kind::Secret);
    }

    #[test]
    fn coord_obf_offsets_masked_in_tree_and_nested_secrets_redacted() {
        let b = base(json!({
            "coord_obf": {"mode": "constant", "offset_x": 160000, "offset_z": -320000}
        }));
        let o = Map::new();
        let cfg = check(&b, &o).unwrap();
        let t = tree(&b, &o, &cfg);
        let s = t.to_string();
        assert!(!s.contains("160000") && !s.contains("-320000"), "{s}");
        let nested = json!([{"url": "https://discord.com/api/webhooks/1/topsecret"}]);
        let r = redact(
            "webhooks: bad https://discord.com/api/webhooks/1/topsecret".to_owned(),
            "webhooks",
            &nested,
        );
        assert!(!r.contains("topsecret"), "{r}");
    }

    #[test]
    fn tree_shows_running_attach_and_pending_only_for_waiting_kinds() {
        let b = Base {
            file: json!({"attach": {"bind": "127.0.0.1:25570"}}),
            boot: over(json!({"attach": {"bind": "127.0.0.1:25570"}})),
        };
        let o = over(json!({"attach": {"bind": "127.0.0.1:25571"}, "reach": 5.0}));
        let cfg = check(&b, &o).unwrap();
        let t = tree(&b, &o, &cfg);
        assert_eq!(t["attach"]["bind"], "127.0.0.1:25570");
        let bind_e = entries(&t, &o, &b.boot, "attach.bind").unwrap();
        assert!(bind_e[0].pending);
        let reach_e = entries(&t, &o, &b.boot, "reach").unwrap();
        assert!(!reach_e[0].pending);
    }

    #[test]
    fn boot_bad_config_preserves_station_and_backup_is_private() {
        let (dir, chambers) = boot_files("bad_cfg_keep_station", r#"{"settings": {"reach": 4.0}}"#);
        let mut st = station::Station::load(&chambers).unwrap();
        assert!(boot(json!({"reach": "nope"}), &mut st, &chambers).is_err());
        assert!(!st.settings.is_empty());
        let has_bad = std::fs::read_dir(&dir).unwrap().filter_map(Result::ok).any(|e| {
            e.file_name().to_string_lossy().starts_with("station.json.bad-")
        });
        assert!(!has_bad);
        let _ = std::fs::remove_dir_all(dir);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let (dir, chambers) = boot_files("bad_priv", r#"{"settings": {"auth_cache": "station.json"}}"#);
            let mut st = station::Station::load(&chambers).unwrap();
            let _ = boot(json!({}), &mut st, &chambers).unwrap();
            let kept = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(Result::ok)
                .find(|e| e.file_name().to_string_lossy().starts_with("station.json.bad-"))
                .unwrap();
            assert_eq!(std::fs::metadata(kept.path()).unwrap().permissions().mode() & 0o777, 0o600);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
