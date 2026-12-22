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
}
