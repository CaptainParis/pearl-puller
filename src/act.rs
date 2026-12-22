//! The bot's hands: small actions sent the way a vanilla client sends them
//! (which packet, in which order, in which tick), shared by the pull, the
//! supplies and the idle code. An anti-cheat compares exactly these against
//! what a real client can do.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use azalea::{
    BlockPos, Vec3,
    core::direction::Direction,
    entity::Physics,
    interact::BlockStatePredictionHandler,
    physics::collision::BlockWithShape,
    prelude::*,
    protocol::packets::game::{
        ServerboundPlayerAction, ServerboundSwing, ServerboundUseItem, s_interact::InteractionHand,
        s_player_action::Action,
    },
};

/// Client ticks between aiming (or choosing a hotbar slot) and the action
/// that needs it. The look and the slot go to the server with the next
/// tick's packets; the tick broadcast holds one tick, which may be the one
/// that was already under way, so one more is waited.
pub const AIM_TICKS: usize = 2;

/// Client ticks a click is given to go out before its swing is dropped.
const CLICK_TICKS: usize = 5;

/// Swing the main hand.
pub fn swing(bot: &Client) {
    bot.write_packet(ServerboundSwing {
        hand: InteractionHand::MainHand,
    });
}

/// A player action that names no block (drop, release, swap hands): sent
/// with the zero position, facing down and sequence 0, as vanilla does.
pub fn player_action(bot: &Client, action: Action) {
    bot.write_packet(ServerboundPlayerAction {
        action,
        pos: BlockPos::default(),
        direction: Direction::Down,
        seq: 0,
    });
}

/// The point of `block` to look at to click it: the middle of its outline
/// (a closed trapdoor is a thin slab, and a look at the block's middle goes
/// past it), or the block's middle when it has none we know of.
fn aim_point(bot: &Client, block: BlockPos) -> Vec3 {
    let state = bot
        .world()
        .ok()
        .and_then(|w| w.read().get_block_state(block));
    let shape = state.map(|s| s.outline_shape(block));
    match shape {
        Some(shape) if !shape.is_empty() => {
            let corner = Vec3::new(block.x as f64, block.y as f64, block.z as f64);
            corner + shape.bounds().get_center()
        }
        _ => block.center(),
    }
}

/// Get ready to click `block` like a player does: stop sneaking (a sneaking
/// player with something in hand uses the item, not the block) and look at
/// the block. The click itself must wait [`AIM_TICKS`]: a click that comes
/// before the look reached the server is one no player can make.
pub fn aim_at_block(bot: &Client, block: BlockPos) {
    if bot.crouching() {
        let _ = bot.set_crouching(false);
    }
    bot.look_at(aim_point(bot, block));
}

/// The last block-prediction sequence the bot used: a click made after this
/// was read has gone out once the sequence is above it ([`click_sent`]).
pub fn click_floor(bot: &Client) -> Option<u32> {
    bot.query_self::<&BlockStatePredictionHandler, _>(|h| h.seq())
        .ok()
}

/// Whether a click made at `floor` ([`click_floor`]) has been sent.
pub fn click_sent(bot: &Client, floor: u32) -> bool {
    click_floor(bot).is_some_and(|seq| seq > floor)
}

/// Swing the arm once the click made at `floor` has gone out, as a vanilla
/// client does after using a block (`UseItemOn`, then `Swing`). No swing if
/// the click doesn't go out within a few ticks.
pub async fn swing_after_click(bot: &Client, floor: u32) {
    for _ in 0..CLICK_TICKS {
        bot.wait_ticks(1).await;
        if click_sent(bot, floor) {
            swing(bot);
            return;
        }
    }
}

/// Use the item in the main hand on nothing (eat it), whatever is under the
/// crosshair. `Client::start_use_item` clicks the block or entity the bot
/// looks at instead, which after a pull is the chamber's trapdoor. False
/// if the bot isn't in a world.
pub fn use_item(bot: &Client) -> bool {
    let sent = bot.query_self::<(&BlockStatePredictionHandler, &azalea::entity::LookDirection), _>(
        |(handler, look)| {
            (
                handler.sequence_counter().next(),
                look.y_rot(),
                look.x_rot(),
            )
        },
    );
    let Ok((seq, y_rot, x_rot)) = sent else {
        return false;
    };
    bot.write_packet(ServerboundUseItem {
        hand: InteractionHand::MainHand,
        seq,
        y_rot,
        x_rot,
    });
    true
}

/// Whether a velocity is that of a player standing on the ground: nothing
/// sideways, and only the pull of gravity downwards.
pub fn standing(velocity: Vec3) -> bool {
    const STILL: f64 = 0.003;
    velocity.x.abs() < STILL && velocity.z.abs() < STILL && velocity.y.abs() < 0.1
}

/// Whether the bot stands still on the ground. Only then may it click in
/// its inventory: a vanilla client can't walk with the inventory open, and
/// anti-cheats flag clicks made on the move.
pub fn stationary(bot: &Client) -> bool {
    bot.component::<Physics>()
        .is_ok_and(|p| p.on_ground() && standing(p.velocity))
}

/// Runs a closure when dropped, unless [`disarm`](Self::disarm)ed: for
/// what must be undone when a task is cancelled halfway.
pub struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> OnDrop<F> {
    pub fn new(f: F) -> Self {
        Self(Some(f))
    }

    /// Don't run the closure.
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// Set while the bot's hands are taken (eating, the inventory open): the
/// idle code must not change the held slot or swap hands meanwhile.
#[derive(Clone, Default)]
pub struct Hands(Arc<AtomicBool>);

impl Hands {
    /// Take the hands until the returned guard is dropped.
    pub fn take(&self) -> impl Drop + use<> {
        let hands = self.0.clone();
        hands.store(true, Ordering::Release);
        OnDrop::new(move || hands.store(false, Ordering::Release))
    }

    pub fn taken(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn on_drop_runs_once_unless_disarmed() {
        let runs = Cell::new(0);
        drop(OnDrop::new(|| runs.set(runs.get() + 1)));
        assert_eq!(runs.get(), 1, "dropped: undone");
        OnDrop::new(|| runs.set(runs.get() + 1)).disarm();
        assert_eq!(runs.get(), 1, "disarmed: left alone");
    }

    /// A future dropped halfway (a cancelled task) still runs its guard:
    /// this is how a cut-short meal sends `ReleaseUseItem`.
    #[test]
    fn a_cancelled_future_runs_its_guard() {
        let released = Cell::new(false);
        let eating = async {
            let _release = OnDrop::new(|| released.set(true));
            std::future::pending::<()>().await;
        };
        let mut eating = Box::pin(eating);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(eating.as_mut().poll(&mut cx).is_pending());
        assert!(!released.get(), "still eating");
        // the task is cancelled: its future is dropped where it waits
        drop(eating);
        assert!(released.get());
    }

    #[test]
    fn hands_are_taken_until_the_guard_drops() {
        let hands = Hands::default();
        assert!(!hands.taken());
        let guard = hands.take();
        assert!(hands.clone().taken(), "clones share the flag");
        drop(guard);
        assert!(!hands.taken());
    }

    #[test]
    fn standing_is_no_sideways_motion() {
        // on the ground the y velocity rests at about -0.0784
        assert!(standing(Vec3::new(0.0, -0.0784, 0.0)));
        assert!(!standing(Vec3::new(0.1, -0.0784, 0.0)), "walking");
        assert!(!standing(Vec3::new(0.0, -0.0784, -0.02)));
        assert!(!standing(Vec3::new(0.0, -0.5, 0.0)), "falling");
        assert!(!standing(Vec3::new(0.0, 0.42, 0.0)), "jumping");
        assert!(!standing(Vec3::new(f64::NAN, 0.0, 0.0)), "NaN");
        assert!(!standing(Vec3::new(0.003, 0.0, 0.0)));
        assert!(!standing(Vec3::new(0.0, -0.1, 0.0)));
        assert!(standing(Vec3::new(0.0029, -0.099, -0.0029)));
    }
}
