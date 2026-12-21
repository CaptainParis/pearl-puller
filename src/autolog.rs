//! Auto disconnect ("autolog", after ZenithProxy): leave the server when
//! something dangerous happens (low health, a totem popped, a stranger in
//! view, thunder), then stay off or come back after a wait. The checks are
//! plain functions of the settings and what the bot saw; [`raise`] does the
//! leaving.

use std::{
    collections::HashSet,
    fmt,
    time::{Duration, Instant},
};

use azalea::prelude::*;
use azalea_inventory::ItemStack;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::{
    Inner, State, attach_active, notify_pilot, server_list, supplies, visual::listed,
    webhook::Event as Hook,
};

/// The entity event id of a totem popping.
pub const TOTEM_EVENT: u8 = 35;
/// Thunder counts above this level (vanilla's `isThundering`).
pub const THUNDER_LEVEL: f32 = 0.9;
/// Ticks between a pop and counting the totems left: the inventory update
/// follows the event.
pub const POP_SETTLE_TICKS: u64 = 5;
/// An autolog wait is doubled for each autolog that follows too soon, up
/// to this (or the set wait, if longer).
const WAIT_CAP: Duration = Duration::from_secs(6 * 3600);
/// Online this long without an autolog: the wait starts over.
const CLEAN_ONLINE: Duration = Duration::from_secs(3600);
/// The most a wait or a totem count may be set to.
const MAX_TOTEMS: u32 = 40;

/// What happens after an autolog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reconnect {
    /// Stay offline until the bot is restarted.
    Never,
    /// Rejoin after this many seconds (more after repeated autologs).
    After(u64),
}

impl Serialize for Reconnect {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Never => s.serialize_str("never"),
            Self::After(n) => s.serialize_u64(*n),
        }
    }
}

impl<'de> Deserialize<'de> for Reconnect {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Seconds(u64),
            Word(String),
        }
        match Raw::deserialize(d)? {
            Raw::Seconds(n) => Ok(Self::After(n)),
            Raw::Word(w) if w.eq_ignore_ascii_case("never") => Ok(Self::Never),
            Raw::Word(_) => Err(serde::de::Error::custom("a number of seconds or \"never\"")),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AutoDisconnect {
    /// Off by default.
    pub enabled: bool,
    /// Leave when health (1 to 20, half hearts) drops to `health_below`.
    pub health: bool,
    pub health_below: u32,
    /// Leave when a totem pops and `min_totems` or fewer are left
    /// (inventory and offhand).
    pub totem_pop: bool,
    pub min_totems: u32,
    /// Leave when a player comes into view who isn't ignored (`visual_range.ignore`),
    /// a chamber owner, on the attach allow list or a friend.
    pub unknown_player: bool,
    /// Leave when it thunders.
    pub thunder: bool,
    /// Also leave while someone is attached.
    pub while_attached: bool,
    /// What happens after: `"never"`, or seconds to wait before rejoining.
    pub reconnect: Reconnect,
}

impl Default for AutoDisconnect {
    fn default() -> Self {
        Self {
            enabled: false,
            health: true,
            health_below: 6,
            totem_pop: false,
            min_totems: 1,
            unknown_player: true,
            thunder: true,
            while_attached: false,
            reconnect: Reconnect::After(300),
        }
    }
}

impl AutoDisconnect {
    pub fn check(&self, max_seconds: u64) -> Result<(), String> {
        if !(1..=20).contains(&self.health_below) {
            return Err("auto_disconnect.health_below must be 1 to 20".to_owned());
        }
        if self.min_totems > MAX_TOTEMS {
            return Err(format!(
                "auto_disconnect.min_totems must be at most {MAX_TOTEMS}"
            ));
        }
        if let Reconnect::After(n) = self.reconnect
            && !(1..=max_seconds).contains(&n)
        {
            return Err(format!(
                "auto_disconnect.reconnect must be \"never\" or 1 to {max_seconds} seconds"
            ));
        }
        Ok(())
    }

    /// Whether strangers in view matter (players must be tracked).
    pub fn watches_players(&self) -> bool {
        self.enabled && self.unknown_player
    }

    pub fn watches_weather(&self) -> bool {
        self.enabled && self.thunder
    }

    pub fn watches_pops(&self) -> bool {
        self.enabled && self.totem_pop
    }
}

/// Why the bot leaves.
#[derive(Clone, Debug, PartialEq)]
pub enum Reason {
    Health { hp: f32, below: u32 },
    TotemPop { left: u32, min: u32 },
    UnknownPlayer { name: String },
    Thunder,
}

impl Reason {
    /// A stable key for the webhook.
    pub fn key(&self) -> &'static str {
        match self {
            Self::Health { .. } => "health",
            Self::TotemPop { .. } => "totem_pop",
            Self::UnknownPlayer { .. } => "unknown_player",
            Self::Thunder => "thunder",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Health { hp, below } => write!(f, "health {hp:.0} (at or below {below})"),
            Self::TotemPop { left, min } => {
                write!(f, "totem popped, {left} left (at or below {min})")
            }
            Self::UnknownPlayer { name } => write!(f, "unknown player {name} in range"),
            Self::Thunder => write!(f, "thunder"),
        }
    }
}

/// Whether an autolog may happen now: the module is on, the bot is in the
/// game (not the queue) and nobody is attached unless `while_attached`.
pub fn allowed(ad: &AutoDisconnect, queue: bool, attached: bool) -> bool {
    ad.enabled && !queue && (!attached || ad.while_attached)
}

pub fn low_health(ad: &AutoDisconnect, hp: f32) -> Option<Reason> {
    (ad.health && hp > 0.0 && hp <= ad.health_below as f32).then_some(Reason::Health {
        hp,
        below: ad.health_below,
    })
}

pub fn few_totems(ad: &AutoDisconnect, left: u32) -> Option<Reason> {
    (ad.totem_pop && left <= ad.min_totems).then_some(Reason::TotemPop {
        left,
        min: ad.min_totems,
    })
}

pub fn thundering(ad: &AutoDisconnect, thunder: bool) -> Option<Reason> {
    (ad.thunder && thunder).then_some(Reason::Thunder)
}

/// Who the bot knows: a player in none of these is a stranger.
pub struct Known<'a> {
    /// `visual_range.ignore`.
    pub ignore: &'a [String],
    pub friends: &'a [String],
    /// Who may attach.
    pub allow: &'a HashSet<Uuid>,
    pub chamber_owner: bool,
}

pub fn stranger(ad: &AutoDisconnect, (uuid, name): (Uuid, &str), known: &Known) -> Option<Reason> {
    let friend = listed(known.ignore, uuid, name)
        || listed(known.friends, uuid, name)
        || known.allow.contains(&uuid)
        || known.chamber_owner;
    (ad.unknown_player && !friend).then(|| Reason::UnknownPlayer {
        name: name.to_owned(),
    })
}

/// Totems in the inventory and the offhand.
pub fn totem_count(slots: &(impl supplies::Slots + ?Sized)) -> u32 {
    let is_totem = |s: &ItemStack| crate::idle::is_totem(s);
    let main = supplies::count(slots, is_totem);
    let offhand = slots.at(crate::idle::OFFHAND).filter(|s| is_totem(s));
    main + offhand.map_or(0, |s| s.count().max(0) as u32)
}

/// How long to wait before rejoining, longer for autologs that follow
/// each other closely.
#[derive(Default)]
pub struct Governor {
    level: u32,
    online_since: Option<Instant>,
}

impl Governor {
    pub fn logged_in(&mut self, now: Instant) {
        self.online_since = Some(now);
    }

    /// The wait after an autolog at `now`, given the set one.
    pub fn wait(&mut self, base: Duration, now: Instant) -> Duration {
        if self
            .online_since
            .is_some_and(|t| now.saturating_duration_since(t) >= CLEAN_ONLINE)
        {
            self.level = 0;
        }
        self.online_since = None;
        let wait = base
            .saturating_mul(2u32.saturating_pow(self.level.min(16)))
            .min(WAIT_CAP.max(base));
        self.level = self.level.saturating_add(1);
        wait
    }
}

/// An autolog under way: what the disconnect event then does.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub message: String,
    /// `None`: stay offline.
    pub wait: Option<Duration>,
}

#[derive(Default)]
pub struct AutoState {
    governor: Governor,
    pub pending: Option<Plan>,
    pub thundering: bool,
    /// The tick a totem pop is counted at.
    pub pop_at: Option<u64>,
}

impl AutoState {
    pub fn logged_in(&mut self, now: Instant) {
        self.governor.logged_in(now);
        self.pending = None;
    }

    /// A new world: the weather and any pop are the old one's.
    pub fn new_world(&mut self) {
        self.thundering = false;
        self.pop_at = None;
    }

    /// The plan for leaving because of `reason`; `None` if one is already
    /// under way.
    pub fn plan(&mut self, ad: &AutoDisconnect, reason: &Reason, now: Instant) -> Option<Plan> {
        if self.pending.is_some() {
            return None;
        }
        let wait = match ad.reconnect {
            Reconnect::Never => None,
            Reconnect::After(s) => Some(self.governor.wait(Duration::from_secs(s), now)),
        };
        let plan = Plan {
            message: reason.to_string(),
            wait,
        };
        self.pending = Some(plan.clone());
        Some(plan)
    }
}

/// Leave because of `reason`, if allowed now: tell the pilot and the
/// webhooks, save the chambers, then disconnect. The disconnect event picks
/// up the plan (see `handle` in main.rs).
pub fn raise(bot: &Client, state: &State, inner: &mut Inner, reason: Reason) {
    let cfg = state.cfg();
    let ad = &cfg.auto_disconnect;
    if inner.autolog.pending.is_some() {
        return;
    }
    let queue = matches!(
        inner.session.phase(std::time::Instant::now()),
        server_list::Phase::Queue { .. }
    );
    let attached = attach_active(bot, state);
    if !allowed(ad, queue, attached) {
        return;
    }
    let Some(plan) = inner.autolog.plan(ad, &reason, Instant::now()) else {
        return;
    };
    let after = match plan.wait {
        Some(w) => format!("rejoining in {}s", w.as_secs()),
        None => "staying offline until restarted".to_owned(),
    };
    println!("auto disconnect: {} ({after})", plan.message);
    notify_pilot(
        state,
        &format!("§c[pp] auto disconnect: §f{} §7({after})", plan.message),
    );
    state.hooks.send(Hook::AutoDisconnect {
        reason: reason.key(),
        message: plan.message,
        reconnect_s: plan.wait.map(|w| w.as_secs()),
    });
    tokio::spawn(leave(bot.clone(), state.clone(), attached));
}

/// Save the chambers, hand the bot back from a pilot, disconnect.
async fn leave(bot: Client, state: State, attached: bool) {
    if attached {
        // the notice goes out first
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    // one write at a time: wait for one that is running
    for _ in 0..20 {
        if !state.inner.lock().saving {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let save = {
        let mut inner = state.inner.lock();
        let save = inner.registry.take_save().unwrap_or_else(|e| {
            eprintln!("couldn't save chambers: {e}");
            None
        });
        inner.saving = save.is_some();
        save
    };
    if let Some(save) = save {
        let result = tokio::task::spawn_blocking(move || save.write()).await;
        let mut inner = state.inner.lock();
        inner.saving = false;
        if !matches!(result, Ok(Ok(()))) {
            eprintln!("couldn't save chambers before the auto disconnect");
            inner.registry.mark_dirty();
        }
    }
    if let Some(handle) = &state.attach {
        handle.detach();
    }
    bot.disconnect();
}

/// The strangers among the players in view, raised.
pub fn scan_players(bot: &Client, state: &State, inner: &mut Inner) {
    let cfg = state.cfg();
    let ad = &cfg.auto_disconnect;
    if !ad.watches_players() || inner.autolog.pending.is_some() || inner.visual.is_empty() {
        return;
    }
    let reason = inner.visual.players().find_map(|(uuid, name)| {
        let known = Known {
            ignore: &cfg.visual_range.ignore,
            friends: &cfg.friends,
            allow: &inner.attach_allow,
            chamber_owner: inner.registry.chambers.iter().any(|c| c.owner == uuid),
        };
        stranger(ad, (uuid, name), &known)
    });
    if let Some(reason) = reason {
        raise(bot, state, inner, reason);
    }
}

/// Once per tick: health, thunder, a counted pop, strangers.
pub fn tick(bot: &Client, state: &State, inner: &mut Inner, tick: u64) {
    let cfg = state.cfg();
    let ad = &cfg.auto_disconnect;
    if !ad.enabled || inner.autolog.pending.is_some() {
        return;
    }
    let mut reason = bot.health().ok().and_then(|hp| low_health(ad, hp));
    reason = reason.or_else(|| thundering(ad, inner.autolog.thundering));
    if reason.is_none() && inner.autolog.pop_at.is_some_and(|at| tick >= at) {
        inner.autolog.pop_at = None;
        let left = supplies::with_inventory(bot, totem_count);
        println!("totem popped: {left} left");
        reason = few_totems(ad, left);
    }
    if let Some(reason) = reason {
        raise(bot, state, inner, reason);
    } else if tick.is_multiple_of(2) {
        scan_players(bot, state, inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() -> AutoDisconnect {
        AutoDisconnect {
            enabled: true,
            ..Default::default()
        }
    }

    fn u(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn health_triggers_at_or_below_the_threshold() {
        let ad = on();
        assert!(low_health(&ad, 7.0).is_none());
        assert!(matches!(
            low_health(&ad, 6.0),
            Some(Reason::Health { below: 6, .. })
        ));
        assert!(low_health(&ad, 1.5).is_some());
        assert!(low_health(&ad, 0.0).is_none(), "dead: nothing to leave");
        let off = AutoDisconnect {
            health: false,
            ..on()
        };
        assert!(low_health(&off, 2.0).is_none());
    }

    #[test]
    fn totem_pops_trigger_at_the_minimum() {
        let ad = AutoDisconnect {
            totem_pop: true,
            min_totems: 2,
            ..on()
        };
        assert!(few_totems(&ad, 3).is_none());
        assert!(few_totems(&ad, 2).is_some());
        assert!(few_totems(&ad, 0).is_some());
        assert!(few_totems(&on(), 0).is_none(), "off by default");
    }

    #[test]
    fn totems_are_counted_in_the_inventory_and_offhand() {
        use azalea_registry::builtin::ItemKind;
        let mut slots = vec![ItemStack::Empty; 46];
        assert_eq!(totem_count(&slots[..]), 0);
        slots[12] = ItemStack::new(ItemKind::TotemOfUndying, 1);
        slots[40] = ItemStack::new(ItemKind::TotemOfUndying, 1);
        slots[45] = ItemStack::new(ItemKind::TotemOfUndying, 1);
        slots[3] = ItemStack::new(ItemKind::TotemOfUndying, 1);
        assert_eq!(totem_count(&slots[..]), 3, "armor slots don't count");
    }

    #[test]
    fn strangers_are_everyone_not_known() {
        let ad = on();
        let allow = HashSet::from([u(4)]);
        let ignore = vec!["Ign".to_owned()];
        let friends = vec!["Pal".to_owned(), u(3).to_string()];
        let known = |owner| Known {
            ignore: &ignore,
            friends: &friends,
            allow: &allow,
            chamber_owner: owner,
        };
        assert_eq!(
            stranger(&ad, (u(1), "Eve"), &known(false)),
            Some(Reason::UnknownPlayer { name: "Eve".into() })
        );
        assert!(
            stranger(&ad, (u(1), "Eve"), &known(true)).is_none(),
            "owner"
        );
        assert!(
            stranger(&ad, (u(1), "ign"), &known(false)).is_none(),
            "ignored"
        );
        assert!(
            stranger(&ad, (u(1), "pal"), &known(false)).is_none(),
            "friend"
        );
        assert!(
            stranger(&ad, (u(3), "Other"), &known(false)).is_none(),
            "friend uuid"
        );
        assert!(
            stranger(&ad, (u(4), "Eve"), &known(false)).is_none(),
            "allow list"
        );
        let off = AutoDisconnect {
            unknown_player: false,
            ..on()
        };
        assert!(stranger(&off, (u(1), "Eve"), &known(false)).is_none());
    }

    #[test]
    fn thunder_triggers_only_when_on() {
        assert!(thundering(&on(), true).is_some());
        assert!(thundering(&on(), false).is_none());
        let off = AutoDisconnect {
            thunder: false,
            ..on()
        };
        assert!(thundering(&off, true).is_none());
    }

    #[test]
    fn the_queue_and_a_pilot_hold_it_back() {
        let ad = on();
        assert!(allowed(&ad, false, false));
        assert!(!allowed(&ad, true, false), "queue");
        assert!(!allowed(&ad, false, true), "attached");
        let attached = AutoDisconnect {
            while_attached: true,
            ..on()
        };
        assert!(allowed(&attached, false, true));
        assert!(!allowed(&attached, true, true), "queue still");
        assert!(!allowed(&AutoDisconnect::default(), false, false), "off");
    }

    #[test]
    fn the_wait_doubles_and_starts_over_after_a_clean_hour() {
        let base = Duration::from_secs(300);
        let mut g = Governor::default();
        let t = Instant::now();
        g.logged_in(t);
        assert_eq!(g.wait(base, t + Duration::from_secs(10)), base);
        g.logged_in(t + Duration::from_secs(400));
        assert_eq!(g.wait(base, t + Duration::from_secs(410)), base * 2);
        g.logged_in(t + Duration::from_secs(900));
        assert_eq!(g.wait(base, t + Duration::from_secs(905)), base * 4);
        // capped
        for i in 0..20 {
            g.logged_in(t + Duration::from_secs(1000 + i));
            let w = g.wait(base, t + Duration::from_secs(1001 + i));
            assert!(w <= WAIT_CAP);
        }
        // an hour online, clean
        let later = t + Duration::from_secs(10_000);
        g.logged_in(later);
        assert_eq!(g.wait(base, later + CLEAN_ONLINE), base);
        // a long set wait is never cut
        let long = Duration::from_secs(86_400);
        assert_eq!(g.wait(long, later + CLEAN_ONLINE), long);
    }

    #[test]
    fn one_autolog_at_a_time_and_never_has_no_wait() {
        let mut st = AutoState::default();
        let now = Instant::now();
        let ad = on();
        let r = Reason::Thunder;
        let p = st.plan(&ad, &r, now).unwrap();
        assert_eq!(p.wait, Some(Duration::from_secs(300)));
        assert_eq!(p.message, "thunder");
        assert!(st.plan(&ad, &r, now).is_none(), "already leaving");
        st.logged_in(now);
        let again = st.plan(&ad, &r, now + Duration::from_secs(1)).unwrap();
        assert_eq!(again.wait, Some(Duration::from_secs(600)), "no loop");
        let never = AutoDisconnect {
            reconnect: Reconnect::Never,
            ..on()
        };
        st.logged_in(now);
        assert_eq!(st.plan(&never, &r, now).unwrap().wait, None);
    }

    #[test]
    fn config_is_checked() {
        assert!(on().check(1000).is_ok());
        let bad = |f: fn(&mut AutoDisconnect)| {
            let mut a = on();
            f(&mut a);
            a.check(1000).is_err()
        };
        assert!(bad(|a| a.health_below = 0));
        assert!(bad(|a| a.health_below = 21));
        assert!(bad(|a| a.min_totems = 41));
        assert!(bad(|a| a.reconnect = Reconnect::After(0)));
        assert!(bad(|a| a.reconnect = Reconnect::After(1001)));
        let mut never = on();
        never.reconnect = Reconnect::Never;
        assert!(never.check(1000).is_ok());
    }

    #[test]
    fn reconnect_reads_a_number_or_never() {
        let get = |s: &str| serde_json::from_str::<Reconnect>(s);
        assert_eq!(get("300").unwrap(), Reconnect::After(300));
        assert_eq!(get("\"never\"").unwrap(), Reconnect::Never);
        assert_eq!(get("\"Never\"").unwrap(), Reconnect::Never);
        assert!(get("\"soon\"").is_err());
        assert!(get("-1").is_err());
        assert_eq!(
            serde_json::to_string(&Reconnect::Never).unwrap(),
            "\"never\""
        );
        assert_eq!(serde_json::to_string(&Reconnect::After(5)).unwrap(), "5");
    }
}
