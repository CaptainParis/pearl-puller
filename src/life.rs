//! Dying and coming back: respawn after a death (after a wait, or never)
//! and the rejoin wait after a disconnect, both as ZenithProxy has them.
//! The decisions are plain functions of the settings and the clock;
//! [`tick`] reads the bot and sends the respawn.

use std::time::{Duration, Instant};

use azalea::{
    prelude::*,
    protocol::packets::game::{ServerboundClientCommand, s_client_command::Action},
};
use serde::{Deserialize, Serialize};

use crate::{Inner, State, attach_active, webhook::Event as Hook};

/// The wait before the first reconnect (`auto_reconnect.delay_s`), doubled
/// for each quick disconnect in a row up to [`RECONNECT_MAX`].
#[cfg(test)]
pub(crate) const RECONNECT_BASE: Duration = Duration::from_secs(5);
pub(crate) const RECONNECT_MAX: Duration = Duration::from_secs(600);
/// A session this long was a real one: the next wait starts over.
pub(crate) const STABLE_SESSION: Duration = Duration::from_secs(300);

/// How long to wait before rejoining: short at first, longer while the
/// server keeps dropping us (a ban, a full queue, a restart loop).
#[derive(Default)]
pub(crate) struct Backoff {
    /// Disconnects in a row after a session shorter than [`STABLE_SESSION`]
    /// (or no session at all).
    quick: u32,
    logged_in: Option<Instant>,
}

impl Backoff {
    pub(crate) fn logged_in(&mut self, now: Instant) {
        self.logged_in = Some(now);
    }

    /// An auto disconnect or manual reconnect set the wait: nothing counts as
    /// a quick disconnect.
    pub(crate) fn reset(&mut self) {
        self.quick = 0;
        self.logged_in = None;
    }

    /// `base` is the first wait. `None` once `max_attempts` (0 is no limit)
    /// quick disconnects came in a row: the bot gives up.
    pub(crate) fn down(
        &mut self,
        now: Instant,
        base: Duration,
        max_attempts: u32,
    ) -> Option<Duration> {
        let stable = self
            .logged_in
            .take()
            .is_some_and(|t| now.saturating_duration_since(t) >= STABLE_SESSION);
        self.quick = if stable {
            1
        } else {
            self.quick.saturating_add(1)
        };
        if max_attempts > 0 && self.quick > max_attempts {
            return None;
        }
        let shift = (self.quick - 1).min(16);
        Some((base * 2u32.pow(shift)).min(RECONNECT_MAX.max(base)))
    }
}

/// Make azalea's rejoin wait `delay` instead of its fixed one. Two places
/// are set, because this runs on the disconnect event, which may come
/// before azalea has set the rejoin up or after: the delay azalea reads
/// when it sets a rejoin up (app-wide, and this app runs one bot), and the
/// rejoin timer on our entity (always scheduled unless a connection task is
/// already running). Azalea's own `ReconnectAttempts` is cleared so its
/// backoff never doubles ours.
pub(crate) fn set_reconnect_delay(bot: &Client, delay: Duration) {
    use azalea::auto_reconnect::{AutoReconnectDelay, InternalReconnectAfter, ReconnectAttempts};
    let mut ecs = bot.ecs.write();
    if let Some(mut wait) = ecs.get_resource_mut::<AutoReconnectDelay>() {
        wait.delay = delay;
    }
    let after = InternalReconnectAfter {
        instant: Instant::now() + delay,
    };
    let Ok(mut entity) = ecs.get_entity_mut(bot.entity) else {
        return;
    };
    entity.remove::<ReconnectAttempts>();
    if !entity.contains::<azalea::join::CreateConnectionTask>() {
        entity.insert(after);
    }
}

/// Restore azalea's default rejoin delay after a successful login.
pub(crate) fn restore_reconnect_delay(bot: &Client, base: Duration) {
    use azalea::auto_reconnect::AutoReconnectDelay;
    let mut ecs = bot.ecs.write();
    if let Some(mut wait) = ecs.get_resource_mut::<AutoReconnectDelay>() {
        wait.delay = base;
    }
}

/// No rejoin at all: the pending one is dropped and a later one is never
/// set up. Only `/connect` or a restart connects again.
pub(crate) fn park_reconnect(bot: &Client) {
    use azalea::auto_reconnect::{AutoReconnectDelay, InternalReconnectAfter};
    let mut ecs = bot.ecs.write();
    if let Some(mut wait) = ecs.get_resource_mut::<AutoReconnectDelay>() {
        // azalea reads the largest delay as "never"
        wait.delay = Duration::MAX;
    }
    if let Ok(mut entity) = ecs.get_entity_mut(bot.entity) {
        let _ = entity.take::<InternalReconnectAfter>();
    }
}

/// Cancel a pending rejoin without clobbering `AutoReconnectDelay` if no
/// rejoin was waiting. Returns `true` iff a pending rejoin was cancelled.
pub(crate) fn cancel_pending_reconnect(bot: &Client) -> bool {
    use azalea::auto_reconnect::{AutoReconnectDelay, InternalReconnectAfter};
    let mut ecs = bot.ecs.write();
    let cancelled = ecs
        .get_entity_mut(bot.entity)
        .ok()
        .and_then(|mut entity| entity.take::<InternalReconnectAfter>())
        .is_some();
    if cancelled
        && let Some(mut wait) = ecs.get_resource_mut::<AutoReconnectDelay>()
    {
        wait.delay = Duration::MAX;
    }
    cancelled
}

/// The bot stays offline: told in the log and to the webhooks, since nobody
/// may be looking. `/pp reconnect` (an owner) or the API's /connect rejoins.
pub(crate) fn gave_up(state: &State, name: String, attempts: u32) {
    eprintln!(
        "ERROR: giving up after {attempts} rejoin attempts (auto_reconnect.max_attempts): \
         staying offline until /pp reconnect, /connect or a restart"
    );
    state.hooks.send(Hook::Disconnected {
        bot: name,
        reason: Some(format!(
            "gave up rejoining after {attempts} attempts: the bot stays offline"
        )),
    });
}

/// Rejoin now, also after [`park_reconnect`] or if the bot ended up offline
/// with no rejoin timer scheduled. False if the bot is online, connecting,
/// handshaking, or already due to reconnect.
pub(crate) fn resume_reconnect(bot: &Client, base: Duration) -> bool {
    use azalea::auto_reconnect::{AutoReconnectDelay, InternalReconnectAfter, ReconnectAttempts};
    let mut ecs = bot.ecs.write();
    let parked = match ecs.get_resource_mut::<AutoReconnectDelay>() {
        Some(mut wait) if wait.delay == Duration::MAX => {
            wait.delay = base;
            true
        }
        _ => false,
    };
    let after = InternalReconnectAfter {
        instant: Instant::now(),
    };
    let Ok(mut entity) = ecs.get_entity_mut(bot.entity) else {
        return false;
    };
    if let Some(mut waiting) = entity.get_mut::<InternalReconnectAfter>() {
        // one that is due already was asked for: azalea joins at its next update
        if waiting.instant <= after.instant {
            return false;
        }
        *waiting = after;
        entity.remove::<ReconnectAttempts>();
        true
    } else {
        let idle_offline = !entity.contains::<azalea::entity::LocalEntity>()
            && !entity.contains::<azalea::join::CreateConnectionTask>()
            && !entity.contains::<azalea::packet::login::InLoginState>()
            && !entity.contains::<azalea::InConfigState>();
        if parked || idle_offline {
            entity.remove::<ReconnectAttempts>();
            entity.insert(after);
            true
        } else {
            false
        }
    }
}

/// How long a login or configuration handshake may sit silent before the
/// watchdog disconnects and lets reconnect retry.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

/// Observed connection state from the ECS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnHealth {
    /// Explicitly parked (`AutoReconnectDelay == Duration::MAX`).
    Parked,
    /// In game (`LocalEntity` present).
    Online,
    /// Opening TCP connection (`CreateConnectionTask` present).
    Connecting,
    /// In login or configuration handshake (`alive` = `RawConnection::is_alive()`).
    Handshaking { alive: bool },
    /// Waiting for a scheduled `InternalReconnectAfter` timer.
    WaitingReconnect,
    /// Offline, not parked, not connecting, not handshaking, and no timer.
    ZombieOffline,
}

/// Action the watchdog should take for the current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchdogAction {
    None,
    Disconnect(&'static str),
    ReconnectNow,
}

/// Snapshot the bot's connection health in a single ECS read.
pub(crate) fn connection_health(bot: &Client) -> ConnHealth {
    use azalea::auto_reconnect::{AutoReconnectDelay, InternalReconnectAfter};
    let ecs = bot.ecs.read();
    if ecs
        .get_resource::<AutoReconnectDelay>()
        .is_some_and(|w| w.delay == Duration::MAX)
    {
        return ConnHealth::Parked;
    }
    let Ok(entity) = ecs.get_entity(bot.entity) else {
        return ConnHealth::ZombieOffline;
    };
    if entity.contains::<azalea::entity::LocalEntity>() {
        ConnHealth::Online
    } else if entity.contains::<azalea::join::CreateConnectionTask>() {
        ConnHealth::Connecting
    } else if entity.contains::<azalea::packet::login::InLoginState>()
        || entity.contains::<azalea::InConfigState>()
    {
        let alive = entity
            .get::<azalea::connection::RawConnection>()
            .is_some_and(|c| c.is_alive());
        ConnHealth::Handshaking { alive }
    } else if entity.contains::<InternalReconnectAfter>() {
        ConnHealth::WaitingReconnect
    } else {
        ConnHealth::ZombieOffline
    }
}

/// Decide what the watchdog should do this tick.
pub(crate) fn watchdog_action(
    health: ConnHealth,
    online: bool,
    idle: Duration,
    zombie_ticks: &mut u32,
) -> WatchdogAction {
    if health != ConnHealth::ZombieOffline {
        *zombie_ticks = 0;
    }
    match health {
        ConnHealth::Parked | ConnHealth::Connecting | ConnHealth::WaitingReconnect => {
            WatchdogAction::None
        }
        ConnHealth::Online => {
            if crate::connection_dead(online, idle) {
                WatchdogAction::Disconnect("no packets from server")
            } else {
                WatchdogAction::None
            }
        }
        ConnHealth::Handshaking { alive: false } => {
            WatchdogAction::Disconnect("connection closed during login")
        }
        ConnHealth::Handshaking { alive: true } => {
            if idle >= HANDSHAKE_TIMEOUT {
                WatchdogAction::Disconnect("login/config handshake timed out")
            } else {
                WatchdogAction::None
            }
        }
        ConnHealth::ZombieOffline => {
            *zombie_ticks = zombie_ticks.saturating_add(1);
            if *zombie_ticks >= 2 {
                *zombie_ticks = 0;
                WatchdogAction::ReconnectNow
            } else {
                WatchdogAction::None
            }
        }
    }
}

/// Silent-connection disconnects in a row that leave the bot still "online"
/// before the process gives up and exits.
pub(crate) const STUCK_TRIES: u32 = 3;

/// True once a "no packets" disconnect has been tried `STUCK_TRIES` times
/// without the bot ever leaving the game.
pub(crate) fn stuck(action: WatchdogAction, health: ConnHealth, tries: &mut u32) -> bool {
    match (action, health) {
        (WatchdogAction::Disconnect(_), ConnHealth::Online) => {
            *tries += 1;
            *tries > STUCK_TRIES
        }
        (_, ConnHealth::Online) => false,
        _ => {
            *tries = 0;
            false
        }
    }
}

/// The longest respawn wait, in milliseconds.
const MAX_RESPAWN_MS: u64 = 60_000;
/// The longest first rejoin wait, in seconds.
const MAX_RECONNECT_S: u64 = 3600;
/// The most rejoin attempts that may be set.
const MAX_ATTEMPTS: u32 = 10_000;
/// A respawn that did not bring the bot back is sent again after this.
const RESEND: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AutoRespawn {
    /// Respawn after dying. Off leaves the bot on the death screen.
    pub enabled: bool,
    /// Milliseconds to wait before it does.
    pub delay_ms: u64,
}

impl Default for AutoRespawn {
    fn default() -> Self {
        Self {
            enabled: true,
            delay_ms: 0,
        }
    }
}

impl AutoRespawn {
    pub fn check(&self) -> Result<(), String> {
        if self.delay_ms > MAX_RESPAWN_MS {
            return Err(format!(
                "auto_respawn.delay_ms must be at most {MAX_RESPAWN_MS} (a minute)"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AutoReconnect {
    /// Seconds before the first rejoin after a disconnect; each quick
    /// disconnect after it doubles the wait (up to 10 minutes, or this if
    /// longer).
    pub delay_s: u64,
    /// Rejoin attempts in a row (sessions under 5 minutes) before the bot
    /// stays offline until `/connect` or a restart. 0 never gives up.
    pub max_attempts: u32,
}

impl Default for AutoReconnect {
    fn default() -> Self {
        Self {
            delay_s: 5,
            max_attempts: 0,
        }
    }
}

impl AutoReconnect {
    pub fn check(&self) -> Result<(), String> {
        if !(1..=MAX_RECONNECT_S).contains(&self.delay_s) {
            return Err(format!(
                "auto_reconnect.delay_s must be 1 to {MAX_RECONNECT_S} seconds"
            ));
        }
        if self.max_attempts > MAX_ATTEMPTS {
            return Err(format!(
                "auto_reconnect.max_attempts must be at most {MAX_ATTEMPTS}"
            ));
        }
        Ok(())
    }

    pub fn base(&self) -> Duration {
        Duration::from_secs(self.delay_s)
    }
}

/// What a tick of [`Death::step`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Step {
    /// The bot just died.
    pub died: bool,
    /// Send the respawn now.
    pub respawn: bool,
}

/// A death between two ticks.
#[derive(Debug, Default)]
pub struct Death {
    since: Option<Instant>,
    sent: Option<Instant>,
}

impl Death {
    /// What to do at `now`: `dead` is whether health is known to be zero;
    /// `human` whether a person controls the bot (they respawn it, and if
    /// they leave it dead the bot does).
    pub fn step(&mut self, cfg: &AutoRespawn, dead: bool, human: bool, now: Instant) -> Step {
        if !dead {
            *self = Self::default();
            return Step::default();
        }
        let mut out = Step::default();
        let since = *self.since.get_or_insert_with(|| {
            out.died = true;
            now
        });
        let waited = now.saturating_duration_since(since) >= Duration::from_millis(cfg.delay_ms);
        let resend = self
            .sent
            .is_none_or(|t| now.saturating_duration_since(t) >= RESEND);
        if cfg.enabled && !human && waited && resend {
            self.sent = Some(now);
            out.respawn = true;
        }
        out
    }
}

/// Whether the bot is dead: health is known and zero (before the first
/// reading it is a placeholder).
pub fn is_dead(bot: &Client, inner: &Inner) -> bool {
    inner.autolog.health_known && bot.health().is_ok_and(|hp| hp <= 0.0)
}

/// Once per tick: tell of a death, respawn if due.
pub fn tick(bot: &Client, state: &State, inner: &mut crate::Guard<'_>) {
    let cfg = state.cfg();
    let dead = is_dead(bot, inner);
    // nothing to read while alive and nothing was going on
    let human = dead && attach_active(bot, state);
    let step = inner
        .death
        .step(&cfg.auto_respawn, dead, human, Instant::now());
    if step.died {
        let name = inner.username.clone().unwrap_or_else(|| bot.username());
        println!("died");
        crate::notify_pilot(state, "§c[pp] the bot died");
        state.hooks.send(Hook::Death { bot: name });
        crate::ops::run_event(bot, state, inner, crate::watch::TaskEvent::Death);
    }
    if step.respawn {
        bot.write_packet(ServerboundClientCommand {
            action: Action::PerformRespawn,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn a_death_is_told_once_and_respawned_at_once_by_default() {
        let (mut d, cfg, t0) = (Death::default(), AutoRespawn::default(), Instant::now());
        assert_eq!(d.step(&cfg, false, false, t0), Step::default());
        let s = d.step(&cfg, true, false, t0);
        assert!(s.died && s.respawn);
        // still dead a moment later: told no more, not sent again yet
        let s = d.step(&cfg, true, false, t0 + Duration::from_millis(100));
        assert_eq!(s, Step::default());
        // the respawn didn't take: sent again
        let s = d.step(&cfg, true, false, t0 + secs(3));
        assert!(!s.died && s.respawn);
        // alive, then dead again: a new death
        d.step(&cfg, false, false, t0 + secs(4));
        assert!(d.step(&cfg, true, false, t0 + secs(5)).died);
    }

    #[test]
    fn the_delay_holds_the_respawn_back() {
        let cfg = AutoRespawn {
            enabled: true,
            delay_ms: 1500,
        };
        let (mut d, t0) = (Death::default(), Instant::now());
        let s = d.step(&cfg, true, false, t0);
        assert!(s.died && !s.respawn);
        assert!(
            !d.step(&cfg, true, false, t0 + Duration::from_millis(1400))
                .respawn
        );
        assert!(
            d.step(&cfg, true, false, t0 + Duration::from_millis(1500))
                .respawn
        );
    }

    #[test]
    fn off_stays_dead_and_a_person_respawns_for_themselves() {
        let (mut d, t0) = (Death::default(), Instant::now());
        let off = AutoRespawn {
            enabled: false,
            delay_ms: 0,
        };
        assert!(d.step(&off, true, false, t0).died);
        assert!(!d.step(&off, true, false, t0 + secs(60)).respawn);
        // a person is attached: the bot waits, and respawns once they leave
        let on = AutoRespawn::default();
        let mut d = Death::default();
        assert!(!d.step(&on, true, true, t0).respawn);
        assert!(d.step(&on, true, false, t0 + secs(5)).respawn);
    }

    #[test]
    fn settings_are_checked() {
        assert!(AutoRespawn::default().check().is_ok());
        let slow = AutoRespawn {
            enabled: true,
            delay_ms: MAX_RESPAWN_MS + 1,
        };
        assert!(slow.check().is_err());
        assert!(AutoReconnect::default().check().is_ok());
        for bad in [
            r#"{"delay_s": 0}"#,
            r#"{"delay_s": 3601}"#,
            r#"{"max_attempts": 10001}"#,
        ] {
            let c: AutoReconnect = serde_json::from_str(bad).unwrap();
            assert!(c.check().is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<AutoReconnect>(r#"{"delay": 3}"#).is_err());
    }

    #[test]
    fn death_resets_cleanly_and_handles_default() {
        let (mut d, cfg, t0) = (Death::default(), AutoRespawn::default(), Instant::now());
        assert!(d.step(&cfg, true, false, t0).died);
        d = Death::default();
        assert!(d.step(&cfg, true, false, t0 + secs(1)).died);
        // out-of-order clock doesn't panic
        assert!(!d.step(&cfg, true, false, t0).died);
    }

    #[test]
    fn backoff_resets_and_handles_saturating_clock() {
        let t0 = Instant::now();
        let mut b = Backoff::default();
        assert_eq!(b.down(t0, secs(5), 0), Some(secs(5)));
        b.logged_in(t0 + secs(10));
        // clock behind logged_in uses saturating_duration_since
        assert_eq!(b.down(t0, secs(5), 0), Some(secs(10)));
        b.reset();
        assert_eq!(b.down(t0, secs(5), 0), Some(secs(5)));
    }

    #[test]
    fn stuck_only_after_repeated_silent_disconnects() {
        let d = WatchdogAction::Disconnect("no packets from server");
        let mut t = 0;
        for _ in 0..STUCK_TRIES {
            assert!(!stuck(d, ConnHealth::Online, &mut t));
            assert!(!stuck(WatchdogAction::None, ConnHealth::Online, &mut t));
        }
        assert!(stuck(d, ConnHealth::Online, &mut t));
        let mut t = STUCK_TRIES;
        assert!(!stuck(WatchdogAction::None, ConnHealth::Connecting, &mut t));
        assert_eq!(t, 0, "leaving the game resets the count");
    }

    #[test]
    fn watchdog_action_recovers_dead_handshakes_and_zombies() {
        let silence = crate::packets::PACKET_SILENCE;
        let mut z = 0;
        assert_eq!(
            watchdog_action(ConnHealth::Parked, true, silence * 10, &mut z),
            WatchdogAction::None
        );
        assert_eq!(
            watchdog_action(ConnHealth::Online, true, silence - secs(1), &mut z),
            WatchdogAction::None
        );
        assert_eq!(
            watchdog_action(ConnHealth::Online, true, silence, &mut z),
            WatchdogAction::Disconnect("no packets from server")
        );
        assert_eq!(
            watchdog_action(ConnHealth::Handshaking { alive: false }, false, secs(0), &mut z),
            WatchdogAction::Disconnect("connection closed during login")
        );
        assert_eq!(
            watchdog_action(
                ConnHealth::Handshaking { alive: true },
                false,
                HANDSHAKE_TIMEOUT - secs(1),
                &mut z
            ),
            WatchdogAction::None
        );
        assert_eq!(
            watchdog_action(
                ConnHealth::Handshaking { alive: true },
                false,
                HANDSHAKE_TIMEOUT,
                &mut z
            ),
            WatchdogAction::Disconnect("login/config handshake timed out")
        );
        assert_eq!(
            watchdog_action(ConnHealth::WaitingReconnect, false, silence * 10, &mut z),
            WatchdogAction::None
        );
        assert_eq!(
            watchdog_action(ConnHealth::Connecting, false, silence * 10, &mut z),
            WatchdogAction::None
        );
        assert_eq!(
            watchdog_action(ConnHealth::ZombieOffline, false, secs(0), &mut z),
            WatchdogAction::None
        );
        assert_eq!(
            watchdog_action(ConnHealth::ZombieOffline, false, secs(0), &mut z),
            WatchdogAction::ReconnectNow
        );
        assert_eq!(
            watchdog_action(ConnHealth::ZombieOffline, false, secs(0), &mut z),
            WatchdogAction::None
        );
        // leaving ZombieOffline resets counter
        assert_eq!(
            watchdog_action(ConnHealth::WaitingReconnect, false, secs(0), &mut z),
            WatchdogAction::None
        );
        assert_eq!(
            watchdog_action(ConnHealth::ZombieOffline, false, secs(0), &mut z),
            WatchdogAction::None
        );
        assert_eq!(
            watchdog_action(ConnHealth::ZombieOffline, false, secs(0), &mut z),
            WatchdogAction::ReconnectNow
        );
    }
}
