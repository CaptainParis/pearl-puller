//! What the bot watches and tells of: stalked players joining or leaving
//! the server, the queue passing a position, the server's session time
//! limit, and tasks (a command run after a delay, every so often, or on an
//! event). The decisions are plain functions; `on_tick` in main.rs feeds
//! them and acts on the result.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::visual::{listed, same_entry, valid_entry};

/// Most entries in `ignore` and `stalk`.
pub const MAX_NAMES: usize = 256;
/// Most positions in `queue_warning` and warnings in `session_limit`.
pub const MAX_MARKS: usize = 16;
/// Most tasks.
pub const MAX_TASKS: usize = 16;
/// The longest task command.
const MAX_COMMAND: usize = 200;
/// The shortest interval, and the longest delay or interval, in seconds.
pub const MIN_INTERVAL_S: u64 = 10;
pub const MAX_DELAY_S: u64 = 7 * 86_400;
/// The longest session limit, in minutes (a week).
const MAX_LIMIT_MIN: u32 = 10_080;
/// The farthest queue position that may be warned at.
const MAX_POSITION: u32 = 100_000;

// names

/// A player entry as stored: a UUID in its hyphenated form, a name as typed.
pub fn normalize_entry(s: &str) -> Option<String> {
    let s = s.trim();
    if !valid_entry(s) {
        return None;
    }
    Some(
        s.parse::<Uuid>()
            .map_or_else(|_| s.to_owned(), |u| u.to_string()),
    )
}

/// `list` with `entry` added or taken out. `None` if that changes nothing.
pub fn edit_names(list: &[String], add: bool, entry: &str) -> Result<Option<Vec<String>>, String> {
    let entry = normalize_entry(entry)
        .ok_or_else(|| "a player name (letters, digits, _) or a UUID".to_owned())?;
    let at = list.iter().position(|e| same_entry(e, &entry));
    match (add, at) {
        (true, Some(_)) | (false, None) => Ok(None),
        (true, None) if list.len() >= MAX_NAMES => Err(format!("at most {MAX_NAMES} entries")),
        (true, None) => {
            let mut out = list.to_vec();
            out.push(entry);
            Ok(Some(out))
        }
        (false, Some(i)) => {
            let mut out = list.to_vec();
            out.remove(i);
            Ok(Some(out))
        }
    }
}

/// Check a list of player entries.
pub fn check_names(key: &str, list: &[String]) -> Result<(), String> {
    if list.len() > MAX_NAMES {
        return Err(format!("{key} holds at most {MAX_NAMES} entries"));
    }
    match list.iter().find(|e| !valid_entry(e)) {
        Some(_) => Err(format!("{key}: an entry is not a player name or UUID")),
        None => Ok(()),
    }
}

// stalk

/// A stalked player who came or went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sighting {
    pub uuid: Uuid,
    pub name: String,
    pub joined: bool,
}

/// The players online at the last look, to tell who came and went.
#[derive(Debug, Default)]
pub struct Stalk {
    seen: Option<HashMap<Uuid, String>>,
}

impl Stalk {
    /// A new session: those online then are not "joined".
    pub fn reset(&mut self) {
        self.seen = None;
    }

    /// The stalked players among those who joined or left since the last
    /// look. The first look only remembers.
    #[cfg(test)]
    pub fn step(&mut self, list: &[String], online: HashMap<Uuid, String>) -> Vec<Sighting> {
        self.step_iter(
            list,
            online.iter().map(|(&u, n)| (u, n.as_str())),
            |u| online.contains_key(u),
        )
    }

    /// Zero-allocation steady-state diff against the live tab list.
    pub fn step_iter<'a>(
        &mut self,
        list: &[String],
        online: impl Iterator<Item = (Uuid, &'a str)>,
        is_online: impl Fn(&Uuid) -> bool,
    ) -> Vec<Sighting> {
        let Some(seen) = self.seen.as_mut() else {
            self.seen = Some(online.map(|(u, n)| (u, n.to_owned())).collect());
            return Vec::new();
        };
        let mut out = Vec::new();
        seen.retain(|uuid, name| {
            if is_online(uuid) {
                true
            } else {
                if listed(list, *uuid, name) {
                    out.push(Sighting {
                        uuid: *uuid,
                        name: name.clone(),
                        joined: false,
                    });
                }
                false
            }
        });
        for (uuid, name) in online {
            if let std::collections::hash_map::Entry::Vacant(e) = seen.entry(uuid) {
                e.insert(name.to_owned());
                if listed(list, uuid, name) {
                    out.push(Sighting {
                        uuid,
                        name: name.to_owned(),
                        joined: true,
                    });
                }
            }
        }
        out.sort_by(|a, b| (&a.name, a.joined).cmp(&(&b.name, b.joined)));
        out
    }
}

// queue

pub fn check_positions(list: &[u32]) -> Result<(), String> {
    if list.len() > MAX_MARKS {
        return Err(format!("queue_warning holds at most {MAX_MARKS} positions"));
    }
    if list.iter().any(|p| !(1..=MAX_POSITION).contains(p)) {
        return Err(format!("queue_warning: positions are 1 to {MAX_POSITION}"));
    }
    Ok(())
}

/// The position that was just passed: the smallest one in `list` that the
/// queue has reached (`now` is at or below it) and was above before. With
/// no earlier reading, any it is at or below.
pub fn queue_crossed(list: &[u32], prev: Option<u32>, now: u32) -> Option<u32> {
    list.iter()
        .copied()
        .filter(|&p| now <= p && prev.is_none_or(|v| v > p))
        .min()
}

#[derive(Debug, Default)]
pub struct QueueWatch {
    prev: Option<u32>,
}

impl QueueWatch {
    /// One look: the queue position, or `None` out of the queue.
    pub fn step(&mut self, list: &[u32], now: Option<u32>) -> Option<u32> {
        let prev = std::mem::replace(&mut self.prev, now);
        queue_crossed(list, prev, now?)
    }
}

/// `queuewarning add|rm <pos>`.
pub fn edit_positions(list: &[u32], add: bool, pos: u32) -> Result<Option<Vec<u32>>, String> {
    let at = list.iter().position(|p| *p == pos);
    match (add, at) {
        (true, Some(_)) | (false, None) => Ok(None),
        (true, None) => {
            let mut out = list.to_vec();
            out.push(pos);
            out.sort_unstable_by(|a, b| b.cmp(a));
            check_positions(&out)?;
            Ok(Some(out))
        }
        (false, Some(i)) => {
            let mut out = list.to_vec();
            out.remove(i);
            Ok(Some(out))
        }
    }
}

// session limit

/// The server's session time limit, as the bot is told it (the bot can't
/// know it): warnings come this many minutes before it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SessionLimit {
    /// Minutes the server lets a session last. 0 is no warnings.
    pub minutes: u32,
    /// Minutes before the end to warn at.
    pub warnings_min: Vec<u32>,
}

impl Default for SessionLimit {
    fn default() -> Self {
        Self {
            minutes: 0,
            warnings_min: vec![10, 5, 1],
        }
    }
}

impl SessionLimit {
    pub fn check(&self) -> Result<(), String> {
        if self.minutes > MAX_LIMIT_MIN {
            return Err(format!(
                "session_limit.minutes must be at most {MAX_LIMIT_MIN} (a week)"
            ));
        }
        if self.warnings_min.len() > MAX_MARKS {
            return Err(format!(
                "session_limit.warnings_min holds at most {MAX_MARKS} entries"
            ));
        }
        if self
            .warnings_min
            .iter()
            .any(|w| !(1..=MAX_LIMIT_MIN).contains(w))
        {
            return Err(format!(
                "session_limit.warnings_min: minutes are 1 to {MAX_LIMIT_MIN}"
            ));
        }
        Ok(())
    }
}

/// The warning to give now: the smallest warning whose time has come and
/// wasn't given yet (the ones passed with it count as given). `online` is
/// how long the session has lasted.
pub fn session_due(
    limit: &SessionLimit,
    online: Duration,
    warned: &mut HashSet<u32>,
) -> Option<u32> {
    if limit.minutes == 0 {
        return None;
    }
    let left = Duration::from_secs(u64::from(limit.minutes) * 60).saturating_sub(online);
    let mut due = None;
    for &w in &limit.warnings_min {
        // a warning at or past the whole limit would fire at once
        if w >= limit.minutes || left > Duration::from_secs(u64::from(w) * 60) {
            continue;
        }
        if warned.insert(w) {
            due = Some(due.map_or(w, |d: u32| d.min(w)));
        }
    }
    due
}

// tasks

/// What starts an event task.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskEvent {
    Connect,
    Disconnect,
    Death,
}

impl TaskEvent {
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "connect" | "connected" | "login" | "join" => Self::Connect,
            "disconnect" | "disconnected" | "logout" => Self::Disconnect,
            "death" | "died" => Self::Death,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Disconnect => "disconnect",
            Self::Death => "death",
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum When {
    /// Once, at this Unix time.
    Timed {
        at: u64,
    },
    /// Every so many seconds, counted from the start.
    Interval {
        every_s: u64,
    },
    Event {
        event: TaskEvent,
    },
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub when: When,
    /// A bot command, as typed after `/pp`.
    pub command: String,
    /// The owner who made it. It runs only while they are one. Unset (a
    /// task in config.json): the operator's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<Uuid>,
}

impl Task {
    pub fn check(&self) -> Result<(), String> {
        let command = self.command.trim();
        if command.is_empty() || command.chars().count() > MAX_COMMAND {
            return Err(format!("a task's command is 1 to {MAX_COMMAND} characters"));
        }
        let event = matches!(self.when, When::Event { .. });
        if let Some(why) = crate::pilot::parse(command).task_refusal(event) {
            return Err(why.to_owned());
        }
        match &self.when {
            When::Timed { .. } => Ok(()),
            When::Interval { every_s } if (MIN_INTERVAL_S..=MAX_DELAY_S).contains(every_s) => {
                Ok(())
            }
            When::Interval { .. } => Err(format!(
                "an interval is {MIN_INTERVAL_S} seconds to {MAX_DELAY_S}"
            )),
            When::Event { .. } => Ok(()),
        }
    }

    /// One line for a list; `now` is Unix seconds.
    pub fn describe(&self, now: u64) -> String {
        let when = match &self.when {
            When::Timed { at } => format!("in {}", duration_text(at.saturating_sub(now))),
            When::Interval { every_s } => format!("every {}", duration_text(*every_s)),
            When::Event { event } => format!("on {}", event.name()),
        };
        format!("{when}: {}", self.command.trim())
    }
}

pub fn check_tasks(tasks: &[Task]) -> Result<(), String> {
    if tasks.len() > MAX_TASKS {
        return Err(format!("tasks holds at most {MAX_TASKS}"));
    }
    for (i, t) in tasks.iter().enumerate() {
        t.check().map_err(|e| format!("tasks[{i}]: {e}"))?;
    }
    Ok(())
}

/// `tasks` with `new` added, if it is valid, not there yet, and there is room.
pub fn add_task(tasks: &[Task], new: Task) -> Result<Vec<Task>, String> {
    new.check()?;
    if tasks.len() >= MAX_TASKS {
        return Err(format!("at most {MAX_TASKS} tasks: remove one first"));
    }
    if tasks.contains(&new) {
        return Err("that task is already there".to_owned());
    }
    let mut out = tasks.to_vec();
    out.push(new);
    Ok(out)
}

/// A delay as seconds: `90`, `90s`, `10m`, `2h` or `1d`.
pub fn parse_duration(text: &str) -> Option<u64> {
    let text = text.trim().to_ascii_lowercase();
    let (n, unit) = match text.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => text.split_at(i),
        None => (text.as_str(), "s"),
    };
    let n: u64 = n.parse().ok()?;
    let mult = match unit {
        "s" | "sec" => 1,
        "m" | "min" => 60,
        "h" | "hr" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    n.checked_mul(mult)
}

/// Seconds as short text: `90s`, `10m`, `2h5m`.
pub fn duration_text(secs: u64) -> String {
    match secs {
        0..=119 => format!("{secs}s"),
        120..=7199 => format!("{}m", secs / 60),
        _ => {
            let (h, m) = (secs / 3600, secs % 3600 / 60);
            if m == 0 {
                format!("{h}h")
            } else {
                format!("{h}h{m}m")
            }
        }
    }
}

/// What a look at the tasks found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Due {
    pub run: Vec<Task>,
    /// Timed tasks that ran: to be removed.
    pub done: Vec<Task>,
}

/// When each interval task runs next. Nothing here is kept in the file: a
/// restart counts every interval anew.
#[derive(Debug, Default)]
pub struct Scheduler {
    next: HashMap<Task, Instant>,
    /// Timed tasks that ran, so one runs once even if it can't be dropped.
    fired: HashSet<Task>,
}

impl Scheduler {
    pub fn due(&mut self, tasks: &[Task], now: Instant, unix: u64) -> Due {
        let mut out = Due::default();
        self.next.retain(|t, _| tasks.contains(t));
        self.fired.retain(|t| tasks.contains(t));
        for t in tasks {
            match &t.when {
                When::Timed { at } if unix >= *at => {
                    if self.fired.insert(t.clone()) {
                        out.run.push(t.clone());
                    }
                    out.done.push(t.clone());
                }
                When::Interval { every_s } => {
                    let every = Duration::from_secs(*every_s);
                    if let Some(next) = self.next.get_mut(t) {
                        if now >= *next {
                            *next = now + every;
                            out.run.push(t.clone());
                        }
                    } else {
                        self.next.insert(t.clone(), now + every);
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// The tasks that run on `event`.
pub fn on_event(tasks: &[Task], event: TaskEvent) -> Vec<Task> {
    tasks
        .iter()
        .filter(|t| t.when == When::Event { event })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    fn online(v: &[(u128, &str)]) -> HashMap<Uuid, String> {
        v.iter()
            .map(|(u, n)| (Uuid::from_u128(*u), (*n).to_owned()))
            .collect()
    }

    #[test]
    fn names_are_added_and_taken_out_once() {
        let list = names(&["Steve"]);
        assert_eq!(
            edit_names(&list, true, "Alex").unwrap(),
            Some(names(&["Steve", "Alex"]))
        );
        assert_eq!(
            edit_names(&list, true, "steve").unwrap(),
            None,
            "already there"
        );
        assert_eq!(edit_names(&list, false, "STEVE").unwrap(), Some(vec![]));
        assert_eq!(edit_names(&list, false, "Alex").unwrap(), None);
        assert!(edit_names(&list, true, "two words").is_err());
        let u = Uuid::from_u128(7);
        let upper = u.simple().to_string().to_uppercase();
        let list = edit_names(&[], true, &upper).unwrap().unwrap();
        assert_eq!(list, [u.to_string()], "a UUID is stored hyphenated");
        assert_eq!(
            edit_names(&list, false, &u.to_string()).unwrap(),
            Some(vec![])
        );
        let full: Vec<String> = (0..MAX_NAMES).map(|i| format!("p{i}")).collect();
        assert!(edit_names(&full, true, "extra").is_err());
        assert!(check_names("stalk", &names(&["bad name"])).is_err());
        assert!(check_names("stalk", &names(&["Steve"])).is_ok());
    }

    #[test]
    fn stalk_tells_a_listed_player_coming_and_going() {
        let list = names(&["Steve"]);
        let mut s = Stalk::default();
        // the first look only remembers: Steve was already here
        assert!(
            s.step(&list, online(&[(1, "Steve"), (2, "Alex")]))
                .is_empty()
        );
        assert!(
            s.step(&list, online(&[(1, "Steve"), (2, "Alex")]))
                .is_empty()
        );
        // Alex isn't listed; Steve leaves
        let out = s.step(&list, online(&[(2, "Alex"), (3, "Bob")]));
        assert_eq!(
            out,
            [Sighting {
                uuid: Uuid::from_u128(1),
                name: "Steve".into(),
                joined: false
            }]
        );
        let out = s.step(&list, online(&[(1, "Steve"), (2, "Alex"), (3, "Bob")]));
        assert_eq!(out.len(), 1);
        assert!(out[0].joined);
        // by UUID too
        let by_id = vec![Uuid::from_u128(3).to_string()];
        let out = s.step(&by_id, online(&[(1, "Steve"), (2, "Alex")]));
        assert_eq!(out.len(), 1);
        assert!(!out[0].joined && out[0].name == "Bob");
        // a new session starts over
        s.reset();
        assert!(s.step(&list, online(&[(1, "Steve")])).is_empty());
        assert!(
            s.step(&[], online(&[])).is_empty(),
            "an empty list tells nothing"
        );
    }

    #[test]
    fn the_queue_warns_once_per_position_passed() {
        let list = [10, 5, 1];
        assert_eq!(queue_crossed(&list, Some(12), 9), Some(10));
        assert_eq!(
            queue_crossed(&list, Some(12), 4),
            Some(5),
            "the nearest one passed"
        );
        assert_eq!(queue_crossed(&list, Some(9), 8), None, "nothing passed");
        assert_eq!(queue_crossed(&list, Some(10), 9), None, "already at 10");
        assert_eq!(queue_crossed(&list, None, 300), None);
        assert_eq!(
            queue_crossed(&list, None, 7),
            Some(10),
            "first reading under it"
        );
        assert_eq!(queue_crossed(&[], Some(9), 1), None);
        let mut w = QueueWatch::default();
        assert_eq!(w.step(&list, Some(20)), None);
        assert_eq!(w.step(&list, Some(10)), Some(10));
        assert_eq!(w.step(&list, Some(10)), None);
        assert_eq!(w.step(&list, Some(6)), None);
        assert_eq!(w.step(&list, Some(5)), Some(5));
        // out of the queue and back: it warns again
        assert_eq!(w.step(&list, None), None);
        assert_eq!(w.step(&list, Some(30)), None);
        assert_eq!(w.step(&list, Some(9)), Some(10));
        // a queue that moved back up then down passes the position again
        assert_eq!(w.step(&list, Some(11)), None);
        assert_eq!(w.step(&list, Some(10)), Some(10));
    }

    #[test]
    fn queue_positions_are_edited_sorted_and_checked() {
        assert_eq!(edit_positions(&[], true, 5).unwrap(), Some(vec![5]));
        assert_eq!(edit_positions(&[5], true, 10).unwrap(), Some(vec![10, 5]));
        assert_eq!(edit_positions(&[10, 5], true, 5).unwrap(), None);
        assert_eq!(edit_positions(&[10, 5], false, 10).unwrap(), Some(vec![5]));
        assert_eq!(edit_positions(&[10], false, 3).unwrap(), None);
        assert!(edit_positions(&[], true, 0).is_err());
        assert!(edit_positions(&[], true, MAX_POSITION + 1).is_err());
        let full: Vec<u32> = (1..=MAX_MARKS as u32).collect();
        assert!(edit_positions(&full, true, 100).is_err());
        assert!(check_positions(&[0]).is_err());
    }

    #[test]
    fn session_warnings_come_once_each_before_the_limit() {
        let limit = SessionLimit {
            minutes: 60,
            warnings_min: vec![10, 5, 1],
        };
        let mut warned = HashSet::new();
        let at = |m: u64, s: u64| Duration::from_secs(m * 60 + s);
        assert_eq!(session_due(&limit, at(40, 0), &mut warned), None);
        assert_eq!(session_due(&limit, at(49, 59), &mut warned), None);
        assert_eq!(session_due(&limit, at(50, 0), &mut warned), Some(10));
        assert_eq!(session_due(&limit, at(50, 30), &mut warned), None, "once");
        assert_eq!(session_due(&limit, at(55, 0), &mut warned), Some(5));
        // a long gap passes two: the nearest is told
        assert_eq!(session_due(&limit, at(59, 30), &mut warned), Some(1));
        assert_eq!(session_due(&limit, at(61, 0), &mut warned), None);
        // off, or a warning past the limit
        let off = SessionLimit {
            minutes: 0,
            ..limit.clone()
        };
        assert_eq!(session_due(&off, at(999, 0), &mut HashSet::new()), None);
        let short = SessionLimit {
            minutes: 5,
            warnings_min: vec![10, 1],
        };
        let mut w = HashSet::new();
        assert_eq!(
            session_due(&short, at(0, 1), &mut w),
            None,
            "10 is longer than the limit"
        );
        assert_eq!(session_due(&short, at(4, 0), &mut w), Some(1));
        assert!(SessionLimit::default().check().is_ok());
        assert!(
            SessionLimit {
                minutes: MAX_LIMIT_MIN + 1,
                ..SessionLimit::default()
            }
            .check()
            .is_err()
        );
        assert!(
            SessionLimit {
                warnings_min: vec![0],
                ..SessionLimit::default()
            }
            .check()
            .is_err()
        );
    }

    fn task(when: When, command: &str) -> Task {
        Task {
            when,
            command: command.to_owned(),
            created_by: None,
        }
    }

    #[test]
    fn tasks_are_checked() {
        let ok = |when, c: &str| task(when, c).check();
        let every = When::Interval { every_s: 60 };
        assert!(ok(every.clone(), "afk on").is_ok());
        assert!(ok(every.clone(), "pp killaura off").is_ok());
        assert!(ok(every.clone(), "say hello").is_ok());
        for good in [
            "set reach 3",
            "set auto_kill.range 4",
            "killaura on",
            "respawn",
        ] {
            assert!(ok(every.clone(), good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "restart",
            "pp restart",
            "tasks list",
            "task list",
            "owner add x",
            "owners add x",
            "webhooks list",
            "hook add https://example.com/x",
            "whitelist add x",
            "wl rm x",
            "kick",
            // the Kelvin sign lowercases to k: still kick
            "\u{212A}ick",
            "\u{212A}ick someone",
            "set account me@example.com",
            "set api.users {}",
            "set tasks []",
            "set webhooks []",
            "set auth microsoft",
            "set server evil.example",
            "set attach.allow x",
            "set attach.commands status",
            "set attach.chat_prefix !",
            "unset webhooks",
            "set coord_obf random",
            "set action_limiter.enabled false",
            "set chat_history.enabled false",
            "set spectators.enabled true",
            "set spectators {\"enabled\": true}",
            "set nonsense 1",
            "set",
            "setup base",
            "reset",
            "help",
            "disconnect",
            "detach",
            "spec on",
            "al off",
            "chathistory off",
            "nonsense",
            "afk maybe",
            "webhook list",
            "apiuser add a b",
            "leave",
            "swap",
            "spectator off",
            "actionlimiter off",
            "coordobf random",
        ] {
            assert!(ok(every.clone(), bad).is_err(), "{bad:?}");
        }
        assert!(
            ok(When::Interval { every_s: 5 }, "afk on").is_err(),
            "too fast"
        );
        assert!(
            ok(
                When::Interval {
                    every_s: MAX_DELAY_S + 1
                },
                "afk on"
            )
            .is_err()
        );
        assert!(ok(When::Timed { at: 1 }, "reconnect").is_ok());
        for event in [TaskEvent::Connect, TaskEvent::Disconnect, TaskEvent::Death] {
            for c in ["requeue", "reconnect", "pp requeue"] {
                assert!(ok(When::Event { event }, c).is_err(), "{c} on {event:?}");
            }
        }
        assert!(
            ok(
                When::Event {
                    event: TaskEvent::Connect
                },
                "reconnect"
            )
            .is_err(),
            "a loop"
        );
        assert!(
            ok(
                When::Event {
                    event: TaskEvent::Death
                },
                &"x".repeat(MAX_COMMAND + 1)
            )
            .is_err()
        );
        let t = task(every.clone(), "afk on");
        let list = add_task(&[], t.clone()).unwrap();
        assert!(add_task(&list, t).is_err(), "twice");
        let full: Vec<Task> = (0..MAX_TASKS)
            .map(|i| {
                task(
                    When::Interval {
                        every_s: 60 + i as u64,
                    },
                    "afk on",
                )
            })
            .collect();
        assert!(check_tasks(&full).is_ok());
        assert!(add_task(&full, task(every, "look on")).is_err(), "bounded");
    }

    #[test]
    fn a_timed_task_runs_once_even_when_it_cannot_be_dropped() {
        let (t0, unix) = (Instant::now(), 1_000_000);
        let timed = task(When::Timed { at: unix + 30 }, "afk on");
        let all = [timed.clone()];
        let mut s = Scheduler::default();
        let d = s.due(&all, t0, unix + 30);
        assert_eq!(d.run, std::slice::from_ref(&timed));
        // the save failed: the task is still listed, and is due, but not run
        for i in 1..5 {
            let d = s.due(&all, t0 + Duration::from_secs(i), unix + 30 + i);
            assert!(d.run.is_empty(), "ran again");
            assert_eq!(d.done, std::slice::from_ref(&timed), "still to be dropped");
        }
        // gone from the list: forgotten (bounded by the list)
        assert!(s.due(&[], t0, unix + 40).done.is_empty());
        assert!(s.fired.is_empty());
    }

    #[test]
    fn a_task_holds_who_made_it_and_old_files_still_load() {
        let who = Uuid::from_u128(7);
        let t = Task {
            created_by: Some(who),
            ..task(When::Interval { every_s: 60 }, "afk on")
        };
        let json = serde_json::to_string(&t).unwrap();
        assert_eq!(serde_json::from_str::<Task>(&json).unwrap(), t);
        let old = r#"{"when": {"kind": "interval", "every_s": 60}, "command": "afk on"}"#;
        assert_eq!(serde_json::from_str::<Task>(old).unwrap().created_by, None);
        assert!(
            !serde_json::to_string(&task(When::Timed { at: 1 }, "afk on"))
                .unwrap()
                .contains("created_by")
        );
    }

    #[test]
    fn timed_run_once_and_intervals_run_every_so_often() {
        let (t0, unix) = (Instant::now(), 1_000_000);
        let timed = task(When::Timed { at: unix + 30 }, "afk on");
        let tick = task(When::Interval { every_s: 60 }, "look on");
        let ev = task(
            When::Event {
                event: TaskEvent::Death,
            },
            "status",
        );
        let all = [timed.clone(), tick.clone(), ev.clone()];
        let mut s = Scheduler::default();
        assert_eq!(
            s.due(&all, t0, unix),
            Due::default(),
            "nothing at the start"
        );
        let d = s.due(&all, t0 + Duration::from_secs(30), unix + 30);
        assert_eq!(
            d,
            Due {
                run: vec![timed.clone()],
                done: vec![timed.clone()]
            }
        );
        // the timed one is gone from the list once done
        let rest = [tick.clone(), ev.clone()];
        assert_eq!(
            s.due(&rest, t0 + Duration::from_secs(59), unix + 59),
            Due::default()
        );
        let d = s.due(&rest, t0 + Duration::from_secs(60), unix + 60);
        assert_eq!(d.run, std::slice::from_ref(&tick));
        assert!(d.done.is_empty());
        assert!(
            s.due(&rest, t0 + Duration::from_secs(61), unix + 61)
                .run
                .is_empty()
        );
        assert_eq!(
            s.due(&rest, t0 + Duration::from_secs(120), unix + 120).run,
            std::slice::from_ref(&tick)
        );
        // removed and added again: counted anew
        s.due(&[], t0 + Duration::from_secs(121), unix + 121);
        assert!(
            s.due(&rest, t0 + Duration::from_secs(130), unix + 130)
                .run
                .is_empty()
        );
        // events
        assert_eq!(on_event(&all, TaskEvent::Death), [ev]);
        assert!(on_event(&all, TaskEvent::Connect).is_empty());
        // a timed task already past when the bot starts runs at once
        let late = task(When::Timed { at: 5 }, "afk on");
        assert_eq!(
            Scheduler::default()
                .due(std::slice::from_ref(&late), t0, unix)
                .run,
            [late]
        );
    }

    #[test]
    fn durations_are_read_and_written() {
        for (text, secs) in [
            ("90", 90),
            ("90s", 90),
            ("10m", 600),
            ("2h", 7200),
            ("1d", 86_400),
            ("15 ", 15),
        ] {
            assert_eq!(parse_duration(text), Some(secs), "{text}");
        }
        for bad in ["", "m", "-5", "1.5h", "5x", "99999999999999999999d"] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
        assert_eq!(duration_text(45), "45s");
        assert_eq!(duration_text(600), "10m");
        assert_eq!(duration_text(7200), "2h");
        assert_eq!(duration_text(7500), "2h5m");
        let t = task(When::Timed { at: 1100 }, "afk on");
        assert_eq!(t.describe(1000), "in 100s: afk on");
        assert_eq!(
            task(When::Interval { every_s: 600 }, "look on").describe(0),
            "every 10m: look on"
        );
        assert_eq!(
            task(
                When::Event {
                    event: TaskEvent::Connect
                },
                "status"
            )
            .describe(0),
            "on connect: status"
        );
    }

    #[test]
    fn tasks_round_trip_as_settings() {
        let json = serde_json::json!([
            {"when": {"kind": "interval", "every_s": 60}, "command": "afk on"},
            {"when": {"kind": "event", "event": "death"}, "command": "status"},
            {"when": {"kind": "timed", "at": 5}, "command": "look on"},
        ]);
        let tasks: Vec<Task> = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&tasks).unwrap(), json);
        assert!(
            serde_json::from_value::<Vec<Task>>(serde_json::json!([{"command": "x"}])).is_err()
        );
    }
}
