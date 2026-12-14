//! Hooks for a combat module. This example has no combat code: the default
//! [`NoCombat`] always says go. A real implementation can pause or abort a
//! pull when someone threatens the chamber or hits the bot.

use azalea::BlockPos;

/// Ordered from least to most cautious, so `max` combines two answers.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Gate {
    Go,
    /// Hold off for now. Paused time still counts toward the job's limits.
    Pause,
    /// Give up on this pull.
    Abort,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Moment {
    /// Asked every tick while a job runs.
    ThreatNearChamber,
    BeforeWalk,
    BeforeClick,
    /// The server says we took damage.
    Hit,
}

pub trait Combat: Send + Sync {
    fn check(&self, _m: Moment, _chamber: BlockPos) -> Gate {
        Gate::Go
    }
}

pub struct NoCombat;
impl Combat for NoCombat {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_combat_always_goes_and_max_is_most_cautious() {
        let pos = BlockPos::new(0, 0, 0);
        assert_eq!(NoCombat.check(Moment::Hit, pos), Gate::Go);
        assert_eq!(Gate::Go.max(Gate::Pause), Gate::Pause);
        assert_eq!(Gate::Abort.max(Gate::Pause), Gate::Abort);
    }
}
