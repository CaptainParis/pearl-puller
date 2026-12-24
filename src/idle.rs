//! What the bot does between pulls, after ShaysBot's modules: swing its arm
//! now and then so the server doesn't kick it as AFK, look at the nearest
//! player, keep a totem of undying in its offhand, and attack hostile mobs
//! in reach with its best weapon. Each is set in the config.

use std::time::Duration;

use azalea::{
    BlockPos, Vec3,
    core::aabb::Aabb,
    ecs::prelude::*,
    entity::{
        Dead, EntityKindComponent, EntityUuid, LocalEntity, Physics, Position,
        dimensions::EntityDimensions,
        inventory::Inventory,
        metadata::{
            AbstractLiving, AbstractMonster, BeeRemainingAngerTime, Creepy, CustomName, Player,
            WolfRemainingAngerTime,
        },
        view_vector,
    },
    physics::clip::{BlockShapeType, ClipContext, FluidPickType, clip},
    prelude::*,
    protocol::packets::game::s_player_action::Action,
};
use azalea_inventory::{ItemStack, operations::SwapClick};
use azalea_registry::builtin::{EntityKind, ItemKind};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    act,
    supplies::{self, HOTBAR_START},
};

/// Player inventory menu slots.
pub(crate) const OFFHAND: usize = 45;
/// The swap target that means the offhand.
const OFFHAND_SWAP: u8 = 40;
/// The hotbar slot a weapon from the main inventory is moved to.
const WEAPON_SLOT: u8 = 0;
/// How far a survival player reaches to hit a mob, from the eyes to the
/// nearest point of the mob's box. A hit from farther is one no vanilla
/// client can make, so `auto_kill.range` never counts for more.
pub const ATTACK_REACH: f64 = 3.0;
/// Ticks after a hand swap before auto-totem looks again: the server's
/// answer (the two slots) takes a moment, and a second swap meanwhile would
/// take the totem back out.
const TOTEM_SETTLE_TICKS: u64 = 40;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AntiAfk {
    /// The master switch: off, none of the actions below happens.
    pub enabled: bool,
    /// Swing the arm every `every_s` seconds while idle, give or take a
    /// fifth (a swing on the exact second, every time, is a bot's).
    pub swing: bool,
    pub every_s: u64,
    /// Turn to a random look every `rotate_ticks` ticks.
    pub rotate: bool,
    pub rotate_ticks: u32,
    /// Step one or two blocks from home and back every `walk_ticks`. Never
    /// during a pull or an attach.
    pub walk: bool,
    pub walk_ticks: u32,
    /// Old setting: a walk always stays on solid floor at home's level.
    pub safe_walk: bool,
    /// Jump every `jump_ticks`, only in water or lava with `only_in_liquid`.
    pub jump: bool,
    pub jump_ticks: u32,
    pub only_in_liquid: bool,
    /// Sneak for half a second every `sneak_ticks`.
    pub sneak: bool,
    pub sneak_ticks: u32,
}

impl Default for AntiAfk {
    fn default() -> Self {
        Self {
            enabled: true,
            swing: true,
            every_s: 60,
            rotate: false,
            rotate_ticks: 600,
            walk: false,
            walk_ticks: 1200,
            safe_walk: true,
            jump: false,
            jump_ticks: 1200,
            only_in_liquid: false,
            sneak: false,
            sneak_ticks: 600,
        }
    }
}

/// The longest action delay, in ticks (a day).
const MAX_AFK_TICKS: u32 = 1_728_000;
/// The shortest: faster is a bot's twitch, not an AFK stop.
const MIN_AFK_TICKS: u32 = 10;

impl AntiAfk {
    pub fn check(&self, max_seconds: u64) -> Result<(), String> {
        // 0 would swing the arm on every tick
        if self.every_s == 0 {
            return Err(
                "anti_afk.every_s must be at least 1 (anti_afk.enabled turns it off)".to_owned(),
            );
        }
        if self.every_s > max_seconds {
            return Err(format!(
                "anti_afk.every_s must be at most {max_seconds} (a day)"
            ));
        }
        for (key, ticks) in [
            ("rotate_ticks", self.rotate_ticks),
            ("walk_ticks", self.walk_ticks),
            ("jump_ticks", self.jump_ticks),
            ("sneak_ticks", self.sneak_ticks),
        ] {
            if !(MIN_AFK_TICKS..=MAX_AFK_TICKS).contains(&ticks) {
                return Err(format!(
                    "anti_afk.{key} must be {MIN_AFK_TICKS} to {MAX_AFK_TICKS} ticks"
                ));
            }
        }
        Ok(())
    }
}

/// The tick an action is next due: `every` ticks from `now`, give or take
/// a fifth. `roll` is a random number (any `u64`).
pub fn next_tick(now: u64, every: u32, roll: u64) -> u64 {
    let every = u64::from(every);
    let fifth = every / 5;
    now + (every - fifth) + roll % (fifth * 2).max(1)
}

/// What the anti-AFK actions should do this tick.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Afk {
    pub rotate: bool,
    pub walk: bool,
    pub jump: bool,
    pub sneak: bool,
    /// The sneak ends.
    pub unsneak: bool,
}

/// When each anti-AFK action is next due. The first time an action is seen
/// on it only sets its time: nothing happens the moment it is turned on.
#[derive(Debug, Default)]
pub struct AfkClock {
    rotate: Option<u64>,
    walk: Option<u64>,
    jump: Option<u64>,
    sneak: Option<u64>,
    unsneak: Option<u64>,
}

/// Ticks a sneak lasts.
const SNEAK_TICKS: u64 = 10;

impl AfkClock {
    /// Forget when the actions are due (the settings changed), but not a
    /// sneak under way: it must still end.
    pub fn reset(&mut self) {
        *self = Self {
            unsneak: self.unsneak,
            ..Self::default()
        };
    }

    /// Whether the bot is to stop sneaking now: the sneak is over, or `now`
    /// (something else needs the bot standing).
    pub fn release(&mut self, tick: u64, now: bool) -> bool {
        if self.unsneak.is_some_and(|t| now || tick >= t) {
            self.unsneak = None;
            return true;
        }
        false
    }

    /// What is due at `tick`; `roll` gives random numbers.
    pub fn due(&mut self, cfg: &AntiAfk, tick: u64, mut roll: impl FnMut() -> u64) -> Afk {
        let mut out = Afk::default();
        if self.unsneak.is_some_and(|t| tick >= t) {
            self.unsneak = None;
            out.unsneak = true;
        }
        if !cfg.enabled {
            return out;
        }
        let mut step = |at: &mut Option<u64>, on: bool, every: u32| -> bool {
            if !on {
                *at = None;
                return false;
            }
            match *at {
                None => {
                    *at = Some(next_tick(tick, every, roll()));
                    false
                }
                Some(t) if tick >= t => {
                    *at = Some(next_tick(tick, every, roll()));
                    true
                }
                Some(_) => false,
            }
        };
        out.rotate = step(&mut self.rotate, cfg.rotate, cfg.rotate_ticks);
        out.walk = step(&mut self.walk, cfg.walk, cfg.walk_ticks);
        out.jump = step(&mut self.jump, cfg.jump, cfg.jump_ticks);
        out.sneak = step(&mut self.sneak, cfg.sneak, cfg.sneak_ticks);
        if out.sneak {
            self.unsneak = Some(tick + SNEAK_TICKS);
        }
        out
    }
}

/// Whether a jump is due to happen: any, or only in liquid.
pub fn may_jump(only_in_liquid: bool, in_liquid: bool) -> bool {
    !only_in_liquid || in_liquid
}

/// Whether the bot is in water or lava.
pub fn in_liquid(bot: &Client) -> bool {
    bot.component::<Physics>()
        .is_ok_and(|p| p.water_fluid_height > 0.0 || p.lava_fluid_height > 0.0)
}

/// How far from home a walk goes at most, in blocks.
pub const WALK_RADIUS: f64 = 2.0;

/// Where to step from `home`, with the bot standing at `from`: a spot within
/// [`WALK_RADIUS`] other than home itself, the first (from where `roll`
/// starts) that is `standable` along the way: every column of the box from
/// `from` to it, and from it to home, at home's height. So no step goes over
/// an edge or a hole, or off the level of home.
const WALK_OFFSETS: [(i32, i32); 12] = [
    (-2, 0),
    (-1, -1),
    (-1, 0),
    (-1, 1),
    (0, -2),
    (0, -1),
    (0, 1),
    (0, 2),
    (1, -1),
    (1, 0),
    (1, 1),
    (2, 0),
];

pub fn walk_target(
    home: BlockPos,
    from: BlockPos,
    roll: u64,
    standable: impl Fn(BlockPos) -> bool,
) -> Option<BlockPos> {
    if from.y != home.y {
        return None;
    }
    let floor = |a: BlockPos, b: BlockPos| {
        (a.x.min(b.x)..=a.x.max(b.x))
            .all(|x| (a.z.min(b.z)..=a.z.max(b.z)).all(|z| standable(BlockPos::new(x, home.y, z))))
    };
    let start = (roll % WALK_OFFSETS.len() as u64) as usize;
    (0..WALK_OFFSETS.len())
        .map(|i| WALK_OFFSETS[(start + i) % WALK_OFFSETS.len()])
        .filter_map(|(dx, dz)| Some(BlockPos::new(home.x.checked_add(dx)?, home.y, home.z.checked_add(dz)?)))
        .find(|&t| floor(from, t) && (from == home || floor(t, home)))
}

/// Whether the bot may stand at `at` (the block at its feet): a full block
/// under it that doesn't hurt, with air at its feet and head. Nothing here
/// walks over a chamber's trapdoor, water or lava.
pub fn standable_in_world(world: &azalea::world::World, at: BlockPos) -> bool {
    use azalea::{physics::collision::BlockWithShape, registry::builtin::BlockKind};
    let block = |p: BlockPos| world.get_block_state(p);
    let floor = block(at.down(1));
    let hurts = |kind: BlockKind| {
        matches!(
            kind,
            BlockKind::MagmaBlock
                | BlockKind::Cactus
                | BlockKind::Campfire
                | BlockKind::SoulCampfire
        )
    };
    floor.is_some_and(|s| s.is_collision_shape_full() && !hurts(BlockKind::from(s)))
        && block(at).is_some_and(|s| s.is_air())
        && block(at.up(1)).is_some_and(|s| s.is_air())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AutoLook {
    pub enabled: bool,
    /// Blocks; players farther away are ignored.
    pub range: f64,
}

impl Default for AutoLook {
    fn default() -> Self {
        Self {
            enabled: true,
            range: 12.0,
        }
    }
}

/// Which weapons auto-kill holds.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WeaponType {
    #[default]
    Any,
    Sword,
    Axe,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WeaponMaterial {
    #[default]
    Any,
    Diamond,
    Netherite,
}

/// Which mob auto-kill goes for first.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    /// The first the world's entity list gives: no search for the nearest.
    None,
    #[default]
    Nearest,
}

/// The longest extra delay between hits, in ticks.
const MAX_ATTACK_DELAY: u32 = 200;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AutoKill {
    /// Off by default: attacking draws attention.
    pub enabled: bool,
    /// Blocks from the bot's eyes to the nearest point of the mob. Vanilla
    /// reach is 3, and more than that counts as 3 ([`ATTACK_REACH`]); at
    /// most 6.
    pub range: f64,
    /// What to attack: entity ids like `"zombified_piglin"` (a gold farm)
    /// and `"hostile"` for every hostile mob except endermen and zombified
    /// piglins. Empty means `["hostile"]`.
    pub mobs: Vec<String>,
    /// Leave mobs with a name tag alone (pets, a farm's named mobs).
    pub skip_named: bool,
    /// Wait for the server's own cooldown, not just the bot's: on a lagging
    /// server (2b2t at 10 TPS) the bot's 20 ticks a second run ahead, and a
    /// hit the bot thinks is charged lands weak.
    pub tps_adapt: bool,
    /// Ticks to wait after a hit on top of the weapon's cooldown.
    pub attack_delay_ticks: u32,
    /// Attack players. Never a friend, a chamber owner, someone on the
    /// attach allow list or in `visual_range.ignore`, nor one the bot can't
    /// name from the tab list.
    pub target_players: bool,
    /// Attack hostile mobs (`mobs`' `"hostile"`; off leaves just the listed
    /// ids).
    pub target_hostile: bool,
    /// Attack neutral mobs: endermen, zombified piglins, wolves, bees, iron
    /// golems, polar bears, llamas, pandas, dolphins and goats.
    pub target_neutral: bool,
    /// Of the neutral mobs, only those shown angry: an enderman that is
    /// staring, a wolf or a bee with anger time. The server doesn't tell
    /// whom the others are angry at, or whether they are, so these are
    /// left alone (name them in `mobs`, or turn this off, to attack them).
    pub only_aggressive: bool,
    /// Hold the best weapon before hitting. Off fights with what is held.
    pub weapon_switch: bool,
    pub weapon_type: WeaponType,
    pub weapon_material: WeaponMaterial,
    /// Check that nothing solid is between the bot and the mob before a
    /// hit. Off hits through blocks, which the server may refuse.
    pub raycast: bool,
    pub priority: Priority,
    /// Parsed from `mobs` by [`AutoKill::check`]. Nothing until then, so a
    /// config that skipped the check attacks nothing rather than every
    /// hostile mob.
    #[serde(skip, default = "Targets::none")]
    targets: Targets,
}

impl Default for AutoKill {
    fn default() -> Self {
        Self {
            enabled: false,
            range: 3.5,
            mobs: Vec::new(),
            skip_named: true,
            tps_adapt: true,
            attack_delay_ticks: 0,
            target_players: false,
            target_hostile: true,
            target_neutral: false,
            only_aggressive: true,
            weapon_switch: true,
            weapon_type: WeaponType::Any,
            weapon_material: WeaponMaterial::Any,
            raycast: true,
            priority: Priority::Nearest,
            targets: Targets::default(),
        }
    }
}

/// Which mobs [`attack_nearest`] goes for.
#[derive(Clone, Debug, PartialEq)]
pub struct Targets {
    /// Hostile mobs, except [`NEUTRAL`].
    pub hostile: bool,
    /// Listed by id; these are attacked even if neutral.
    pub kinds: Vec<EntityKind>,
    /// The [`NEUTRAL_MOBS`] too.
    pub neutral: bool,
    /// Of those, only the ones shown angry.
    pub only_angry: bool,
}

impl Default for Targets {
    fn default() -> Self {
        Self {
            hostile: true,
            kinds: Vec::new(),
            neutral: false,
            only_angry: true,
        }
    }
}

impl Targets {
    fn none() -> Self {
        Self {
            hostile: false,
            kinds: Vec::new(),
            neutral: false,
            only_angry: true,
        }
    }

    pub fn parse(mobs: &[String]) -> Result<Self, String> {
        if mobs.is_empty() {
            return Ok(Self::default());
        }
        let mut t = Self::none();
        for m in mobs {
            let m = m.trim().to_ascii_lowercase();
            if m == "hostile" {
                t.hostile = true;
                continue;
            }
            let kind: EntityKind = m
                .parse()
                .map_err(|()| "auto_kill.mobs: an entry is not an entity id".to_owned())?;
            if kind == EntityKind::Player {
                return Err(
                    "auto_kill.mobs: players are not listed here (see auto_kill.target_players)"
                        .into(),
                );
            }
            if !t.kinds.contains(&kind) {
                t.kinds.push(kind);
            }
        }
        Ok(t)
    }

    /// Whether a mob of `kind` (a monster or not) is a target. `angry` is
    /// whether the mob shows anger, if its kind tells.
    pub fn wants(&self, kind: EntityKind, monster: bool, angry: Option<bool>) -> bool {
        self.kinds.contains(&kind)
            || (self.hostile && monster && !NEUTRAL.contains(&kind))
            || (self.neutral
                && NEUTRAL_MOBS.contains(&kind)
                && (!self.only_angry || angry == Some(true)))
    }
}

impl AutoKill {
    /// Checks `range` and `attack_delay_ticks` and parses `mobs`; called
    /// once when the config loads.
    pub fn check(&mut self) -> Result<(), String> {
        if !(self.range > 0.0 && self.range <= 6.0) {
            return Err("auto_kill.range must be over 0 and at most 6 blocks".into());
        }
        if self.attack_delay_ticks > MAX_ATTACK_DELAY {
            return Err(format!(
                "auto_kill.attack_delay_ticks must be at most {MAX_ATTACK_DELAY}"
            ));
        }
        self.targets = Targets::parse(&self.mobs)?;
        self.targets.hostile &= self.target_hostile;
        self.targets.neutral = self.target_neutral;
        self.targets.only_angry = self.only_aggressive;
        Ok(())
    }

    /// Whether a mob is one to hit.
    pub fn wants(&self, kind: EntityKind, monster: bool, named: bool, angry: Option<bool>) -> bool {
        self.targets.wants(kind, monster, angry) && !(self.skip_named && named)
    }

    /// How far the bot hits: `range`, but never past what vanilla reaches.
    pub fn reach(&self) -> f64 {
        self.range.min(ATTACK_REACH)
    }
}

/// Mobs that count as monsters but only fight back when attacked: not
/// part of `"hostile"` (list them by id to attack them).
const NEUTRAL: [EntityKind; 2] = [EntityKind::Enderman, EntityKind::ZombifiedPiglin];

/// What `target_neutral` goes for.
const NEUTRAL_MOBS: [EntityKind; 11] = [
    EntityKind::Enderman,
    EntityKind::ZombifiedPiglin,
    EntityKind::Wolf,
    EntityKind::Bee,
    EntityKind::IronGolem,
    EntityKind::PolarBear,
    EntityKind::Llama,
    EntityKind::TraderLlama,
    EntityKind::Panda,
    EntityKind::Dolphin,
    EntityKind::Goat,
];

/// Whether a mob shows anger: only some kinds say (an enderman's stare, a
/// wolf's or a bee's anger time).
pub fn shows_anger(
    kind: EntityKind,
    creepy: Option<bool>,
    wolf: Option<i32>,
    bee: Option<i32>,
) -> Option<bool> {
    match kind {
        EntityKind::Enderman => creepy,
        EntityKind::Wolf => wolf.map(|t| t > 0),
        EntityKind::Bee => bee.map(|t| t > 0),
        _ => None,
    }
}

/// Weapons, best first, with their type and whether they are diamond or
/// netherite.
const WEAPONS: [(ItemKind, WeaponType, WeaponMaterial); 12] = [
    (
        ItemKind::NetheriteSword,
        WeaponType::Sword,
        WeaponMaterial::Netherite,
    ),
    (
        ItemKind::DiamondSword,
        WeaponType::Sword,
        WeaponMaterial::Diamond,
    ),
    (
        ItemKind::NetheriteAxe,
        WeaponType::Axe,
        WeaponMaterial::Netherite,
    ),
    (
        ItemKind::DiamondAxe,
        WeaponType::Axe,
        WeaponMaterial::Diamond,
    ),
    (ItemKind::IronSword, WeaponType::Sword, WeaponMaterial::Any),
    (ItemKind::IronAxe, WeaponType::Axe, WeaponMaterial::Any),
    (ItemKind::StoneSword, WeaponType::Sword, WeaponMaterial::Any),
    (ItemKind::StoneAxe, WeaponType::Axe, WeaponMaterial::Any),
    (
        ItemKind::GoldenSword,
        WeaponType::Sword,
        WeaponMaterial::Any,
    ),
    (
        ItemKind::WoodenSword,
        WeaponType::Sword,
        WeaponMaterial::Any,
    ),
    (ItemKind::GoldenAxe, WeaponType::Axe, WeaponMaterial::Any),
    (ItemKind::WoodenAxe, WeaponType::Axe, WeaponMaterial::Any),
];

/// The best weapon's inventory slot (hotbar preferred among equals).
#[cfg(test)]
pub fn best_weapon(slots: &(impl supplies::Slots + ?Sized)) -> Option<usize> {
    best_weapon_of(slots, WeaponType::Any, WeaponMaterial::Any, true)
}

/// [`best_weapon`] among the weapons of this type and material. When
/// `include_main` is false, only the hotbar is searched (for moving bots).
pub fn best_weapon_of(
    slots: &(impl supplies::Slots + ?Sized),
    kind: WeaponType,
    material: WeaponMaterial,
    include_main: bool,
) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for slot in supplies::slots_hotbar_first() {
        if !include_main && slot < HOTBAR_START {
            break;
        }
        let Some(item) = slots.at(slot) else { continue };
        let Some(rank) = WEAPONS.iter().position(|(w, t, m)| {
            *w == item.kind()
                && (kind == WeaponType::Any || kind == *t)
                && (material == WeaponMaterial::Any || material == *m)
        }) else {
            continue;
        };
        if best.is_none_or(|(r, _)| rank < r) {
            best = Some((rank, slot));
        }
    }
    best.map(|(_, slot)| slot)
}

/// How long to hold off after a hit: the weapon's cooldown (`cooldown`
/// ticks) and `extra` ticks on top.
pub fn hold_after_hit(cooldown: f32, extra: u32) -> Duration {
    // a NaN or infinite cooldown (odd attributes) must not panic: cap at a minute
    let ticks = f64::from(cooldown).clamp(0.0, 1200.0);
    let ticks = if ticks.is_nan() { 0.0 } else { ticks };
    Duration::from_secs_f64((ticks + f64::from(extra)) * 0.05)
}

#[cfg(test)]
#[test]
fn odd_cooldowns_dont_panic() {
    assert_eq!(hold_after_hit(f32::INFINITY, 0), Duration::from_secs(60));
    assert_eq!(hold_after_hit(f32::NAN, 0), Duration::ZERO);
    assert_eq!(hold_after_hit(-3.0, 2), Duration::from_millis(100));
}

/// When the arm swings next: `every` from `now`, give or take a fifth.
/// `roll` is a random number (any `u64`).
pub fn next_swing(now: std::time::Instant, every: Duration, roll: u64) -> std::time::Instant {
    let fifth = every / 5;
    // 0 to two fifths, minus one: -20% to +20%
    let spread = fifth.saturating_mul(2).as_millis().max(1) as u64;
    now + (every - fifth) + Duration::from_millis(roll % spread)
}

/// Look at the nearest other player in `range`.
pub fn look_at_player(bot: &Client, range: f64) {
    let Ok(me) = bot.eye_position() else { return };
    let nearest =
        bot.nearest_entity_by::<&Position, (With<Player>, Without<LocalEntity>)>(|p: &Position| {
            me.distance_to(**p) <= range
        });
    if let Ok(Some(player)) = nearest
        && let Ok(pos) = player.position()
    {
        bot.look_at(pos.up(1.62));
    }
}

pub(crate) fn is_totem(s: &ItemStack) -> bool {
    s.kind() == ItemKind::TotemOfUndying
}

/// What auto-totem does next.
#[derive(Debug, PartialEq)]
pub enum TotemStep {
    /// The offhand has a totem, or there is none to put there.
    Nothing,
    /// Hold this hotbar slot (it has a totem); swap hands on a later call.
    Select(u8),
    /// The held slot has a totem: swap hands.
    SwapHands,
    /// Move the totem in this main-inventory slot to the offhand with a
    /// click in the open inventory.
    Click(usize),
}

/// The next step that gets a totem into the offhand. A totem in the hotbar
/// goes there by the swap-hands key, which a player may press on the move:
/// no inventory click. One in the main inventory needs a click, so only if
/// `may_click` (the bot stands still with nothing else to do).
pub fn totem_step(
    slots: &(impl supplies::Slots + ?Sized),
    selected: u8,
    may_click: bool,
) -> TotemStep {
    if slots.at(OFFHAND).is_some_and(is_totem) {
        return TotemStep::Nothing;
    }
    if slots
        .at(HOTBAR_START + usize::from(selected))
        .is_some_and(is_totem)
    {
        return TotemStep::SwapHands;
    }
    match supplies::find(slots, is_totem) {
        Some(slot) if slot >= HOTBAR_START => TotemStep::Select((slot - HOTBAR_START) as u8),
        Some(slot) if may_click => TotemStep::Click(slot),
        _ => TotemStep::Nothing,
    }
}

/// What auto-totem and the totem alerts do besides keeping a totem.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TotemOptions {
    /// Take a totem into the offhand only once health (half hearts) is
    /// below this; until then the offhand is left as it is, and a totem is
    /// not taken out again. 0 keeps one there always.
    pub health: u32,
    /// Tell the admin (and the webhooks) when a totem pops.
    pub pop_alert: bool,
    /// Tell them when the last totem has popped.
    pub no_totems_alert: bool,
}

impl TotemOptions {
    pub fn check(&self) -> Result<(), String> {
        if self.health > 20 {
            return Err("totem.health must be 0 to 20 (half hearts)".to_owned());
        }
        Ok(())
    }

    /// Whether the totem pops are to be counted.
    pub fn watches_pops(&self) -> bool {
        self.pop_alert || self.no_totems_alert
    }
}

/// Whether auto-totem should have a totem in the offhand at `hp`.
pub fn totem_wanted(health_below: u32, hp: f32) -> bool {
    health_below == 0 || hp < health_below as f32
}

/// The armour pieces, best tier last: head, chest, legs, feet.
const ARMOR: [[ItemKind; 6]; 4] = [
    [
        ItemKind::LeatherHelmet,
        ItemKind::GoldenHelmet,
        ItemKind::ChainmailHelmet,
        ItemKind::IronHelmet,
        ItemKind::DiamondHelmet,
        ItemKind::NetheriteHelmet,
    ],
    [
        ItemKind::LeatherChestplate,
        ItemKind::GoldenChestplate,
        ItemKind::ChainmailChestplate,
        ItemKind::IronChestplate,
        ItemKind::DiamondChestplate,
        ItemKind::NetheriteChestplate,
    ],
    [
        ItemKind::LeatherLeggings,
        ItemKind::GoldenLeggings,
        ItemKind::ChainmailLeggings,
        ItemKind::IronLeggings,
        ItemKind::DiamondLeggings,
        ItemKind::NetheriteLeggings,
    ],
    [
        ItemKind::LeatherBoots,
        ItemKind::GoldenBoots,
        ItemKind::ChainmailBoots,
        ItemKind::IronBoots,
        ItemKind::DiamondBoots,
        ItemKind::NetheriteBoots,
    ],
];
/// The first armour slot of the inventory menu (head); chest, legs and
/// feet follow.
const ARMOR_START: usize = 5;
/// The hotbar slot an armour piece from the main inventory goes to.
const ARMOR_HOTBAR: u8 = 8;

/// An armour piece's tier (1 leather to 6 netherite) in slot `part`.
fn armor_rank(part: usize, kind: ItemKind) -> Option<usize> {
    ARMOR[part].iter().position(|k| *k == kind).map(|i| i + 1)
}

/// What auto-armor does next.
#[derive(Debug, PartialEq, Eq)]
pub enum ArmorMove {
    /// Shift-click this slot: an empty armour slot takes the piece.
    Shift(usize),
    /// Move the piece in this main-inventory slot to the hotbar, to be
    /// swapped in on the next call.
    ToHotbar(usize),
    /// Swap the worn piece in this armour slot with the hotbar slot's.
    Swap { worn: usize, hotbar: u8 },
}

/// The next move that puts better armour on, if the inventory has any: a
/// piece of a higher tier than the worn one (or any, over an empty slot).
/// A slot with something else in it (an elytra) is left alone.
pub fn armor_step(slots: &(impl supplies::Slots + ?Sized)) -> Option<ArmorMove> {
    for part in 0..4 {
        let worn_slot = ARMOR_START + part;
        let worn = match slots.at(worn_slot) {
            Some(item) if !item.is_empty() => match armor_rank(part, item.kind()) {
                Some(rank) => rank,
                None => continue,
            },
            _ => 0,
        };
        let mut best: Option<(usize, usize)> = None;
        for slot in supplies::slots_hotbar_first() {
            let rank = slots
                .at(slot)
                .and_then(|item| armor_rank(part, item.kind()))
                .filter(|r| *r > worn);
            if let Some(rank) = rank
                && best.is_none_or(|(r, _)| rank > r)
            {
                best = Some((rank, slot));
            }
        }
        let Some((_, slot)) = best else { continue };
        return Some(if worn == 0 {
            ArmorMove::Shift(slot)
        } else if slot >= HOTBAR_START {
            ArmorMove::Swap {
                worn: worn_slot,
                hotbar: (slot - HOTBAR_START) as u8,
            }
        } else {
            ArmorMove::ToHotbar(slot)
        });
    }
    None
}

/// Ticks after an armour click before the next one (the server's answer
/// takes a moment).
pub const ARMOR_SETTLE_TICKS: u64 = 20;

/// Make one [`armor_step`]; true if a click was made. Only while the bot
/// may click, with no container open, from what it carries.
pub fn equip_armor(bot: &Client) -> bool {
    let Ok(inv) = bot.component::<Inventory>() else {
        return false;
    };
    if inv.id != 0 {
        return false;
    }
    let step = armor_step(&*inv.inventory_menu);
    drop(inv);
    let Some(step) = step else { return false };
    let Ok(Some(menu)) = bot.open_inventory() else {
        return false;
    };
    match step {
        ArmorMove::Shift(slot) => menu.shift_click(slot),
        ArmorMove::ToHotbar(slot) => menu.click(SwapClick {
            source_slot: slot as u16,
            target_slot: ARMOR_HOTBAR,
        }),
        ArmorMove::Swap { worn, hotbar } => menu.click(SwapClick {
            source_slot: worn as u16,
            target_slot: hotbar,
        }),
    }
    true
}

/// Auto-totem between two calls.
#[derive(Default)]
pub struct Totem {
    /// Nothing before this tick (see [`TOTEM_SETTLE_TICKS`]).
    pub(crate) settle_until: u64,
    /// The tick a hotbar slot was chosen for the swap:
    /// the swap follows [`act::AIM_TICKS`] later, when the server has the
    /// slot.
    swapping: Option<u64>,
}

impl Totem {
    #[cfg(test)]
    pub fn start_swap(&mut self) {
        self.swapping = Some(0);
    }

    /// Whether a hotbar slot was chosen for a swap that hasn't happened
    /// yet. Nothing else may change the held slot meanwhile (auto-kill
    /// choosing its weapon would undo it, over and over), and
    /// [`equip_totem`] is to be called every tick until it is done.
    pub fn swapping(&self) -> bool {
        self.swapping.is_some()
    }
}

/// Keep a totem in the offhand: one [`totem_step`] per call. `may_click`
/// says whether the bot may click in its inventory now.
pub fn equip_totem(bot: &Client, totem: &mut Totem, tick: u64, may_click: bool) {
    if tick < totem.settle_until {
        let confirmed = bot.component::<Inventory>().is_ok_and(|inv| {
            inv.inventory_menu
                .slot(OFFHAND)
                .is_some_and(|s| s.kind() == ItemKind::TotemOfUndying && !s.is_empty())
        });
        if confirmed {
            totem.settle_until = 0;
        }
        return;
    }
    if totem
        .swapping
        .is_some_and(|since| tick < since + act::AIM_TICKS as u64)
    {
        return;
    }
    // a slot chosen earlier is only good for a swap now: anything else
    // (the totem is gone, another slot is held) starts over next time
    let chosen = totem.swapping.take();
    let step = bot.component::<Inventory>().map(|inv| {
        // a container is open: its menu has the slots, not ours
        if inv.id != 0 {
            return TotemStep::Nothing;
        }
        totem_step(&*inv.inventory_menu, inv.selected_hotbar_slot, may_click)
    });
    match step {
        Ok(TotemStep::Select(slot)) if chosen.is_none() => {
            bot.set_selected_hotbar_slot(slot);
            totem.swapping = Some(tick);
        }
        Ok(TotemStep::SwapHands) => {
            act::player_action(bot, Action::SwapItemWithOffhand);
            totem.settle_until = tick + TOTEM_SETTLE_TICKS;
        }
        Ok(TotemStep::Click(slot)) => {
            // the inventory is closed again when the handle drops
            if let Ok(Some(inv)) = bot.open_inventory() {
                inv.click(SwapClick {
                    source_slot: slot as u16,
                    target_slot: OFFHAND_SWAP,
                });
                totem.settle_until = tick + TOTEM_SETTLE_TICKS;
            }
        }
        Ok(TotemStep::Select(_) | TotemStep::Nothing) | Err(_) => {}
    }
}

/// How far `eye` is from the nearest point of `target`: 0 inside it. This
/// is the distance the server's reach check uses.
pub fn distance_to_box(eye: Vec3, target: &Aabb) -> f64 {
    let nearest = Vec3::new(
        eye.x.clamp(target.min.x, target.max.x),
        eye.y.clamp(target.min.y, target.max.y),
        eye.z.clamp(target.min.z, target.max.z),
    );
    eye.distance_to(nearest)
}

/// Where a look along `view` from `eye` meets `target` within `reach`:
/// what the crosshair is on, if it is on the mob at all.
pub fn crosshair_on(eye: Vec3, view: Vec3, reach: f64, target: &Aabb) -> Option<Vec3> {
    if target.contains(eye) {
        return Some(eye);
    }
    target.clip(eye, eye + view * reach)
}

/// Ticks a mob behind a block is left alone before the bot looks at it
/// again (2 s).
const BLOCKED_TICKS: u64 = 40;
const MAX_BLOCKED: usize = 64;
const MAX_REAIMS: u8 = 2;

/// The mob auto-kill is going for.
#[derive(Default)]
pub struct Attack {
    /// The mob and the tick the bot aimed at it.
    aimed: Option<(Entity, u64)>,
    /// Failed re-aims in a row on the current target.
    reaims: u8,
    /// Mobs behind a block or un-aimable, and until when they are skipped.
    blocked: Vec<(Entity, u64)>,
    /// When the bot last hit.
    last_hit: Option<std::time::Instant>,
    /// No hit before this (`auto_kill.attack_delay_ticks`).
    not_before: Option<std::time::Instant>,
}

impl Attack {
    /// Whether a mob is being aimed at (the idle look must leave the
    /// bot's head alone meanwhile).
    pub fn aiming(&self) -> bool {
        self.aimed.is_some()
    }

    fn block(&mut self, target: Entity, tick: u64) {
        self.blocked.retain(|&(_, until)| tick < until);
        if self.blocked.len() >= MAX_BLOCKED {
            self.blocked.remove(0);
        }
        self.blocked.push((target, tick + BLOCKED_TICKS));
    }
}

/// A point inside `target` whose ray from `eye` lands within `reach`: prefers
/// the center, falling back to vertical bands (for bottom-slab / half-block
/// slits) and then the nearest point nudged slightly inward.
pub fn aim_point(eye: Vec3, target: &Aabb, reach: f64) -> Vec3 {
    aim_point_clear(eye, target, reach, false, |_| true)
        .unwrap_or_else(|| target.get_center())
}

/// Like [`aim_point`], optionally requiring the ray hit point to pass `clear`
/// when `raycast` is true. Returns `None` if no candidate point is both in
/// reach and unobstructed.
pub fn aim_point_clear(
    eye: Vec3,
    target: &Aabb,
    reach: f64,
    raycast: bool,
    mut clear: impl FnMut(Vec3) -> bool,
) -> Option<Vec3> {
    let center = target.get_center();
    let h = target.max.y - target.min.y;
    let nearest = Vec3::new(
        eye.x.clamp(target.min.x, target.max.x),
        eye.y.clamp(target.min.y, target.max.y),
        eye.z.clamp(target.min.z, target.max.z),
    );
    let nudged = nearest + (center - nearest) * 0.05;
    let candidates = [
        center,
        Vec3::new(center.x, target.min.y + h * 0.85, center.z),
        Vec3::new(center.x, target.min.y + h * 0.65, center.z),
        Vec3::new(center.x, target.min.y + h * 0.35, center.z),
        Vec3::new(center.x, target.min.y + h * 0.20, center.z),
        Vec3::new(center.x, target.min.y + h * 0.06, center.z),
        nudged,
        nearest,
    ];
    for pt in candidates {
        let dir = pt - eye;
        let len = dir.length();
        let hit = if len == 0.0 {
            Some(eye)
        } else {
            crosshair_on(eye, dir / len, reach, target)
        };
        if let Some(hit_pt) = hit
            && (!raycast || clear(hit_pt))
        {
            return Some(pt);
        }
    }
    None
}

/// Whether a hit now is a full one on the server too. The bot's cooldown
/// counts its own ticks, 20 a second; the server's counts server ticks, so
/// at `tps` under 20 it needs the cooldown's ticks at the server's rate.
fn charged(bot: &Client, kill: &AutoKill, attack: &Attack, tps: Option<f64>) -> bool {
    if bot.has_attack_cooldown()
        || attack
            .not_before
            .is_some_and(|t| std::time::Instant::now() < t)
    {
        return false;
    }
    let (true, Some(tps), Some(last)) = (kill.tps_adapt, tps, attack.last_hit) else {
        return true;
    };
    let delay = bot
        .component::<azalea::entity::Attributes>()
        .map(|a| azalea::attack::get_attack_strength_delay(&a))
        .unwrap_or(0.0);
    last.elapsed().as_secs_f64()
        >= server_cooldown_s(delay, tps) + f64::from(kill.attack_delay_ticks) * 0.05
}

/// Seconds the server needs for a cooldown of `delay` ticks at `tps`,
/// with a tick to spare (the estimate lags a change in TPS).
pub fn server_cooldown_s(delay: f32, tps: f64) -> f64 {
    let delay = if delay.is_nan() {
        0.0
    } else {
        f64::from(delay).clamp(0.0, 1200.0)
    };
    let tps = if tps.is_nan() {
        20.0
    } else {
        tps.clamp(1.0, 20.0)
    };
    (delay + 1.0) / tps
}

/// The mob's box, if it is still there and alive.
fn target_box(bot: &Client, target: Entity) -> Option<Aabb> {
    let mob = azalea::EntityRef::new(bot.clone(), target);
    if mob.get_component::<Dead>().is_some() {
        return None;
    }
    let (pos, dimensions) = (mob.position().ok()?, mob.dimensions().ok()?);
    Some(dimensions.make_bounding_box(pos))
}

/// Whether nothing solid is between `eye` and `point` inside an already-locked world.
fn clear_line_in_world(world: &azalea::world::World, eye: Vec3, point: Vec3) -> bool {
    let context = ClipContext {
        from: eye,
        to: point,
        block_shape_type: BlockShapeType::Outline,
        fluid_pick_type: FluidPickType::None,
    };
    clip(&world.chunks, context).miss
}

/// Whether nothing solid is between `eye` and `point`.
fn clear_line(bot: &Client, eye: Vec3, point: Vec3) -> bool {
    let Ok(world) = bot.world() else { return false };
    let world = world.read();
    clear_line_in_world(&world, eye, point)
}

/// Hold the best weapon: a hotbar one by choosing its slot, one from the
/// main inventory by a click (only if `may_click`; else the bot fights with
/// what it holds).
fn hold_weapon(bot: &Client, kill: &AutoKill, may_click: bool) {
    let Some(slot) = supplies::find_to_click(bot, |m| {
        best_weapon_of(m, kill.weapon_type, kill.weapon_material, may_click)
    }) else {
        return;
    };
    let hotbar = if slot >= HOTBAR_START {
        (slot - HOTBAR_START) as u8
    } else if may_click && let Ok(Some(inv)) = bot.open_inventory() {
        inv.click(SwapClick {
            source_slot: slot as u16,
            target_slot: WEAPON_SLOT,
        });
        WEAPON_SLOT
    } else {
        return;
    };
    if bot.selected_hotbar_slot().is_ok_and(|s| s != hotbar) {
        bot.set_selected_hotbar_slot(hotbar);
    }
}

/// What the target search reads of each living entity.
type Row<'a> = (
    Entity,
    &'a Position,
    &'a EntityDimensions,
    &'a EntityKindComponent,
    bool,
    Option<&'a CustomName>,
    &'a EntityUuid,
    Option<&'a Creepy>,
    Option<&'a WolfRemainingAngerTime>,
    Option<&'a BeeRemainingAngerTime>,
    Option<&'a azalea::player::GameProfileComponent>,
);

type RowQuery = (
    Entity,
    &'static Position,
    &'static EntityDimensions,
    &'static EntityKindComponent,
    Has<AbstractMonster>,
    Option<&'static CustomName>,
    &'static EntityUuid,
    Option<&'static Creepy>,
    Option<&'static WolfRemainingAngerTime>,
    Option<&'static BeeRemainingAngerTime>,
    Option<&'static azalea::player::GameProfileComponent>,
);

/// Living entities only: attacking an item, an XP orb or an arrow gets the
/// bot kicked, and they never die, so a listed one would be hit forever.
type RowFilter = (With<AbstractLiving>, Without<LocalEntity>, Without<Dead>);

/// Whether the bot may hit this player (UUID and name): no friend, owner,
/// puller or anyone else it protects. Called with the world locked: it must
/// not read the client.
pub type MayHit<'a> = &'a dyn Fn(Uuid, &str) -> bool;

/// Whether a row is a mob or player to hit, in reach, not just blocked.
fn is_target(
    row: Row<'_>,
    kill: &AutoKill,
    eye: Vec3,
    blocked: &[(Entity, u64)],
    tick: u64,
    may_hit: MayHit,
) -> bool {
    let (entity, p, dimensions, kind, monster, name, uuid, creepy, wolf, bee, profile) = row;
    if blocked
        .iter()
        .any(|&(mob, until)| mob == entity && tick < until)
    {
        return false;
    }
    let in_reach = || distance_to_box(eye, &dimensions.make_bounding_box(**p)) <= kill.reach();
    if **kind == EntityKind::Player {
        // checked last: only a player in reach is looked up. One whose name
        // isn't known can't be checked against the lists: left alone
        return kill.target_players
            && in_reach()
            && profile.is_some_and(|p| may_hit(**uuid, &p.name));
    }
    let wanted = {
        let angry = shows_anger(
            **kind,
            creepy.map(|c| c.0),
            wolf.map(|w| w.0),
            bee.map(|b| b.0),
        );
        kill.wants(**kind, monster, name.is_some_and(|n| n.0.is_some()), angry)
    };
    wanted && in_reach()
}

/// The wanted, non-blocked mob within reach: the nearest, or any with
/// `priority: none`. Everything is decided in the one query, no lookups per
/// mob.
fn nearest_target(
    bot: &Client,
    kill: &AutoKill,
    eye: Vec3,
    blocked: &[(Entity, u64)],
    tick: u64,
    may_hit: MayHit,
) -> Option<Entity> {
    let wants = |row: Row<'_>| is_target(row, kill, eye, blocked, tick, may_hit);
    match kill.priority {
        Priority::Nearest => bot.nearest_entity_id_by::<RowQuery, RowFilter>(wants),
        Priority::None => bot.any_entity_id_by::<RowQuery, RowFilter>(wants),
    }
    .ok()
    .flatten()
}

/// Whether `target`, if a player, may still be hit.
fn still_wanted(bot: &Client, target: Entity, may_hit: MayHit) -> bool {
    let mob = azalea::EntityRef::new(bot.clone(), target);
    if mob
        .get_component::<EntityKindComponent>()
        .is_none_or(|k| **k != EntityKind::Player)
    {
        return true;
    }
    let uuid = mob.get_component::<EntityUuid>().map(|u| **u);
    let name = mob
        .get_component::<azalea::player::GameProfileComponent>()
        .map(|p| p.name.clone());
    matches!((uuid, name), (Some(u), Some(n)) if may_hit(u, &n))
}

/// Whether the line to the mob is clear: always, with `raycast` off.
#[cfg(test)]
pub fn sight(raycast: bool, clear: impl FnOnce() -> bool) -> bool {
    !raycast || clear()
}

/// Pick a target and an aim point for it. With `raycast` on, collects all
/// valid candidates under one ECS lock, sorts if `Priority::Nearest`, and picks
/// the first with a clear ray under a single world read lock.
fn select_target(
    bot: &Client,
    kill: &AutoKill,
    eye: Vec3,
    blocked: &[(Entity, u64)],
    tick: u64,
    may_hit: MayHit,
) -> Option<(Entity, Vec3)> {
    if !kill.raycast {
        let target = nearest_target(bot, kill, eye, blocked, tick, may_hit)?;
        let on = target_box(bot, target)?;
        return Some((target, aim_point(eye, &on, kill.reach())));
    }
    let world_arc = bot.world().ok()?;
    let mut candidates: Vec<(Entity, Aabb, f64)> = {
        let mut ecs = bot.ecs.write();
        let mut q = ecs.query_filtered::<RowQuery, RowFilter>();
        q.iter(&ecs)
            .filter(|row| is_target(*row, kill, eye, blocked, tick, may_hit))
            .map(|row| {
                let (entity, p, dimensions, ..) = row;
                (
                    entity,
                    dimensions.make_bounding_box(**p),
                    eye.distance_squared_to(**p),
                )
            })
            .collect()
    };
    if kill.priority == Priority::Nearest {
        candidates.sort_unstable_by(|a, b| a.2.total_cmp(&b.2));
    }
    let world = world_arc.read();
    for (entity, aabb, _) in candidates {
        if let Some(pt) = aim_point_clear(eye, &aabb, kill.reach(), true, |p| {
            clear_line_in_world(&world, eye, p)
        }) {
            return Some((entity, pt));
        }
    }
    None
}

/// One step of auto-kill, as a player fights: on a tick that `scan`s, pick
/// the nearest wanted mob in reach (and unobstructed when `raycast` is on),
/// hold the best weapon and look at a visible point on the mob;
/// [`act::AIM_TICKS`] later, when the server has the look and the slot, hit it.
/// With `raycast` off, a jostled mob still gets hit right away instead of
/// endlessly re-aiming. Returns whether a mob is being fought (aimed at or hit).
pub fn attack_nearest(
    bot: &Client,
    kill: &AutoKill,
    attack: &mut Attack,
    (tick, scan, may_click): (u64, bool, bool),
    tps: Option<f64>,
    may_hit: MayHit,
) -> bool {
    let Ok(eye) = bot.eye_position() else {
        attack.aimed = None;
        return false;
    };
    let visible_aim = |eye: Vec3, on: &Aabb| -> Option<Vec3> {
        if !kill.raycast {
            return Some(aim_point(eye, on, kill.reach()));
        }
        let world = bot.world().ok()?;
        let world = world.read();
        aim_point_clear(eye, on, kill.reach(), true, |p| {
            clear_line_in_world(&world, eye, p)
        })
    };
    let do_attack = |attack: &mut Attack, target: Entity| {
        bot.attack(target);
        let now = std::time::Instant::now();
        attack.last_hit = Some(now);
        attack.not_before = (kill.attack_delay_ticks > 0).then(|| {
            let cooldown = bot
                .component::<azalea::entity::Attributes>()
                .map(|a| azalea::attack::get_attack_strength_delay(&a))
                .unwrap_or(0.0);
            now + hold_after_hit(cooldown, kill.attack_delay_ticks)
        });
        attack.aimed = None;
        attack.reaims = 0;
    };
    let Some((target, aimed_at)) = attack.aimed else {
        if !scan || !charged(bot, kill, attack, tps) {
            return false;
        }
        let Some((target, pt)) = select_target(bot, kill, eye, &attack.blocked, tick, may_hit)
        else {
            return false;
        };
        if kill.weapon_switch {
            hold_weapon(bot, kill, may_click);
        }
        attack.reaims = 0;
        bot.look_at(pt);
        attack.aimed = Some((target, tick));
        return true;
    };
    let on = target_box(bot, target).filter(|on| distance_to_box(eye, on) <= kill.reach());
    let Some(on) = on else {
        // dead, gone or out of reach
        attack.aimed = None;
        return false;
    };
    // a player who became one to protect since the aim is let go
    if !still_wanted(bot, target, may_hit) {
        attack.aimed = None;
        return false;
    }
    if tick < aimed_at + act::AIM_TICKS as u64 || !charged(bot, kill, attack, tps) {
        let Some(pt) = visible_aim(eye, &on) else {
            attack.aimed = None;
            attack.reaims = 0;
            attack.block(target, tick);
            return false;
        };
        bot.look_at(pt);
        return true;
    }
    let hit = bot
        .direction()
        .map(view_vector)
        .ok()
        .and_then(|view| crosshair_on(eye, view, kill.reach(), &on));
    if !kill.raycast {
        if hit.is_none() {
            bot.look_at(aim_point(eye, &on, kill.reach()));
        }
        do_attack(attack, target);
        return true;
    }
    match hit {
        Some(point) if clear_line(bot, eye, point) => {
            do_attack(attack, target);
        }
        _ if attack.reaims < MAX_REAIMS => {
            if let Some(pt) = visible_aim(eye, &on) {
                attack.reaims += 1;
                bot.look_at(pt);
                attack.aimed = Some((target, tick));
            } else {
                attack.aimed = None;
                attack.reaims = 0;
                attack.block(target, tick);
                return false;
            }
        }
        _ => {
            attack.aimed = None;
            attack.reaims = 0;
            attack.block(target, tick);
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn the_cooldown_follows_the_servers_tps() {
        // a sword: 12.5 ticks
        assert!((server_cooldown_s(12.5, 20.0) - 0.675).abs() < 1e-9);
        assert!((server_cooldown_s(12.5, 10.0) - 1.35).abs() < 1e-9);
        assert!(
            (server_cooldown_s(12.5, 0.1) - 13.5).abs() < 1e-9,
            "at least 1 TPS"
        );
        assert!(
            (server_cooldown_s(12.5, 40.0) - 0.675).abs() < 1e-9,
            "at most 20"
        );
    }

    #[test]
    fn best_weapon_ranks_kind_then_hotbar() {
        let mut slots = vec![ItemStack::Empty; 46];
        slots[10] = ItemStack::new(ItemKind::IronSword, 1);
        slots[38] = ItemStack::new(ItemKind::StoneSword, 1);
        assert_eq!(best_weapon(&slots[..]), Some(10), "iron beats stone");
        slots[40] = ItemStack::new(ItemKind::IronSword, 1);
        assert_eq!(
            best_weapon(&slots[..]),
            Some(40),
            "same kind: the hotbar one"
        );
        assert_eq!(best_weapon(&vec![ItemStack::Empty; 46][..]), None);
    }

    fn slots_with(items: &[(usize, ItemKind)]) -> Vec<ItemStack> {
        let mut slots = vec![ItemStack::Empty; 46];
        for &(i, kind) in items {
            slots[i] = ItemStack::new(kind, 1);
        }
        slots
    }

    /// A totem in the hotbar goes to the offhand without any inventory
    /// click (hold its slot, then swap hands); one in the main inventory
    /// only by a click, and only when the bot may click.
    #[test]
    fn a_totem_gets_to_the_offhand_without_clicks_on_the_move() {
        let totem = ItemKind::TotemOfUndying;
        let step = |items: &[(usize, ItemKind)], selected, may_click| {
            totem_step(&slots_with(items)[..], selected, may_click)
        };
        // in the offhand already, or none at all
        assert_eq!(
            step(&[(OFFHAND, totem), (38, totem)], 0, true),
            TotemStep::Nothing
        );
        assert_eq!(step(&[(38, ItemKind::Bread)], 0, true), TotemStep::Nothing);
        // hotbar slot 2 (menu slot 38): hold it first, then swap hands
        for may_click in [false, true] {
            assert_eq!(step(&[(38, totem)], 0, may_click), TotemStep::Select(2));
            assert_eq!(step(&[(38, totem)], 2, may_click), TotemStep::SwapHands);
        }
        // the held slot wins over an earlier hotbar slot: no slot change
        assert_eq!(
            step(&[(36, totem), (40, totem)], 4, false),
            TotemStep::SwapHands
        );
        // the hotbar wins over the main inventory
        assert_eq!(
            step(&[(12, totem), (44, totem)], 0, true),
            TotemStep::Select(8)
        );
        // main inventory only: a click, never while moving or busy
        assert_eq!(step(&[(12, totem)], 0, true), TotemStep::Click(12));
        assert_eq!(step(&[(12, totem)], 0, false), TotemStep::Nothing);
    }

    /// Reach is measured from the eyes to the nearest point of the mob's
    /// box (as the server does), and never past vanilla's 3 blocks.
    #[test]
    fn reach_is_to_the_box_and_capped() {
        let mob = Aabb {
            min: Vec3::new(2.0, 0.0, -0.3),
            max: Vec3::new(2.6, 1.95, 0.3),
        };
        let eye = Vec3::new(0.0, 1.62, 0.0);
        assert_eq!(distance_to_box(eye, &mob), 2.0, "to the near face");
        assert_eq!(distance_to_box(Vec3::new(2.3, 1.0, 0.0), &mob), 0.0);
        // above a short mob: the distance to its top, not to its feet
        let chicken = Aabb {
            min: Vec3::new(-0.2, 0.0, -0.2),
            max: Vec3::new(0.2, 0.7, 0.2),
        };
        assert!((distance_to_box(eye, &chicken) - 0.92).abs() < 1e-9);
        let mut kill = AutoKill::default();
        assert_eq!(kill.reach(), ATTACK_REACH, "3.5 by default: capped");
        kill.range = 6.0;
        assert_eq!(kill.reach(), 3.0);
        kill.range = 2.5;
        assert_eq!(kill.reach(), 2.5);
    }

    /// The hit only goes out with the crosshair on the mob: a look at the
    /// middle of its box is, a look over a short mob's head is not.
    #[test]
    fn the_crosshair_must_be_on_the_mob() {
        let eye = Vec3::new(0.0, 1.62, 0.0);
        let chicken = Aabb {
            min: Vec3::new(1.8, 0.0, -0.2),
            max: Vec3::new(2.2, 0.7, 0.2),
        };
        let toward = |point: Vec3| {
            let d = point - eye;
            d * (1.0 / d.length())
        };
        let middle = toward(chicken.get_center());
        assert!(crosshair_on(eye, middle, 3.0, &chicken).is_some());
        // a block above its feet (the old aim): over its head
        let over = toward(Vec3::new(2.0, 1.0, 0.0));
        assert_eq!(crosshair_on(eye, over, 3.0, &chicken), None);
        // on it, but farther than the reach
        assert_eq!(crosshair_on(eye, middle, 1.0, &chicken), None);
        // inside the mob: always on it
        assert!(crosshair_on(chicken.get_center(), over, 3.0, &chicken).is_some());
    }

    /// Anti-AFK swings come 80% to 120% of `every` apart, not on the dot.
    #[test]
    fn swings_are_jittered_by_a_fifth() {
        let now = std::time::Instant::now();
        let every = Duration::from_secs(60);
        let mut seen = std::collections::HashSet::new();
        for roll in (0..10_000u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15)) {
            let wait = next_swing(now, every, roll) - now;
            assert!(wait >= Duration::from_secs(48) && wait < Duration::from_secs(72));
            seen.insert(wait.as_secs());
        }
        assert!(seen.len() > 20, "spread over the window: {}", seen.len());
        // a 1 s interval still works
        let short = next_swing(now, Duration::from_secs(1), 12345) - now;
        assert!(short >= Duration::from_millis(800) && short < Duration::from_millis(1200));
    }

    #[test]
    fn config_defaults() {
        assert!(AntiAfk::default().enabled);
        assert!(AutoLook::default().enabled);
        assert!(!AutoKill::default().enabled, "off unless asked for");
        let k: AutoKill = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert_eq!(k.range, 3.5);
        assert!(serde_json::from_str::<AutoLook>(r#"{"rnage": 1}"#).is_err());
    }

    #[test]
    fn kill_targets() {
        let t =
            |mobs: &[&str]| Targets::parse(&mobs.iter().map(|m| m.to_string()).collect::<Vec<_>>());
        let hostile = t(&[]).unwrap();
        assert!(hostile.wants(EntityKind::Zombie, true, None));
        assert!(
            !hostile.wants(EntityKind::ZombifiedPiglin, true, None),
            "neutral by default"
        );
        assert!(!hostile.wants(EntityKind::Enderman, true, None));
        assert!(!hostile.wants(EntityKind::Cow, false, None));
        // a gold farm: only zombified piglins
        let gold = t(&["zombified_piglin"]).unwrap();
        assert!(gold.wants(EntityKind::ZombifiedPiglin, true, None));
        assert!(!gold.wants(EntityKind::Zombie, true, None), "nothing else");
        let both = t(&["hostile", "minecraft:Zombified_Piglin", "zombified_piglin"]).unwrap();
        assert!(
            both.wants(EntityKind::ZombifiedPiglin, true, None)
                && both.wants(EntityKind::Skeleton, true, None)
        );
        assert_eq!(both.kinds.len(), 1);
        assert!(t(&["zombie_pigman"]).is_err());
        assert!(t(&["player"]).is_err());
        let mut k: AutoKill = serde_json::from_str(r#"{"enabled": true, "range": 7}"#).unwrap();
        assert!(k.check().is_err());
        let mut k: AutoKill = serde_json::from_str(r#"{"mobs": ["zombified_piglin"]}"#).unwrap();
        assert!(
            !k.wants(EntityKind::Zombie, true, false, None),
            "unchecked: attacks nothing, not every hostile mob"
        );
        k.check().unwrap();
        assert!(k.skip_named);
        assert!(k.wants(EntityKind::ZombifiedPiglin, true, false, None));
        assert!(
            !k.wants(EntityKind::ZombifiedPiglin, true, true, None),
            "name-tagged"
        );
        assert!(!k.wants(EntityKind::Zombie, true, false, None));
        k.skip_named = false;
        assert!(k.wants(EntityKind::ZombifiedPiglin, true, true, None));
        let mut k = AutoKill::default();
        assert!(
            k.wants(EntityKind::Zombie, true, false, None),
            "default: hostile"
        );
        k.check().unwrap();
        assert!(k.wants(EntityKind::Zombie, true, false, None));
    }

    #[test]
    fn weapons_are_filtered_by_type_and_material() {
        let slots = slots_with(&[
            (10, ItemKind::NetheriteSword),
            (11, ItemKind::DiamondAxe),
            (12, ItemKind::IronSword),
            (37, ItemKind::DiamondSword),
        ]);
        let pick = |t, m| best_weapon_of(&slots[..], t, m, true);
        assert_eq!(pick(WeaponType::Any, WeaponMaterial::Any), Some(10));
        assert_eq!(pick(WeaponType::Axe, WeaponMaterial::Any), Some(11));
        assert_eq!(pick(WeaponType::Sword, WeaponMaterial::Diamond), Some(37));
        assert_eq!(pick(WeaponType::Any, WeaponMaterial::Diamond), Some(37));
        assert_eq!(pick(WeaponType::Axe, WeaponMaterial::Netherite), None);
        assert_eq!(pick(WeaponType::Sword, WeaponMaterial::Netherite), Some(10));
        assert_eq!(
            best_weapon_of(&slots[..], WeaponType::Any, WeaponMaterial::Any, false),
            Some(37),
            "hotbar only when moving"
        );
        let iron = slots_with(&[(12, ItemKind::IronSword)]);
        assert_eq!(
            best_weapon_of(&iron[..], WeaponType::Any, WeaponMaterial::Diamond, true),
            None,
            "iron isn't diamond"
        );
    }

    fn checked_kill(json: &str) -> AutoKill {
        let mut k: AutoKill = serde_json::from_str(json).unwrap();
        k.check().unwrap();
        k
    }

    #[test]
    fn hostile_and_neutral_targets_follow_their_switches() {
        let hostile_off = checked_kill(r#"{"target_hostile": false}"#);
        assert!(!hostile_off.wants(EntityKind::Zombie, true, false, None));
        // a listed id is still attacked with hostile off
        let listed = checked_kill(r#"{"target_hostile": false, "mobs": ["cow"]}"#);
        assert!(listed.wants(EntityKind::Cow, false, false, None));
        assert!(!listed.wants(EntityKind::Zombie, true, false, None));
        let both = checked_kill(r#"{"mobs": ["hostile", "cow"], "target_hostile": false}"#);
        assert!(!both.wants(EntityKind::Skeleton, true, false, None));
        // neutral: off by default, angry ones by default when on
        assert!(!checked_kill("{}").wants(EntityKind::Wolf, false, false, Some(true)));
        let neutral = checked_kill(r#"{"target_neutral": true}"#);
        assert!(neutral.wants(EntityKind::Enderman, true, false, Some(true)));
        assert!(!neutral.wants(EntityKind::Enderman, true, false, Some(false)));
        assert!(
            !neutral.wants(EntityKind::Wolf, false, false, None),
            "can't tell"
        );
        assert!(
            neutral.wants(EntityKind::Zombie, true, false, None),
            "hostile too"
        );
        assert!(
            !neutral.wants(EntityKind::Cow, false, false, None),
            "not neutral"
        );
        let any = checked_kill(r#"{"target_neutral": true, "only_aggressive": false}"#);
        for kind in NEUTRAL_MOBS {
            assert!(any.wants(kind, false, false, None), "{kind:?}");
        }
        // a name tag still protects it
        assert!(!any.wants(EntityKind::Wolf, false, true, None));
        // only listed ids with no hostile: an angry-only neutral list
        let k = checked_kill(r#"{"target_hostile": false, "target_neutral": true}"#);
        assert!(!k.wants(EntityKind::Zombie, true, false, None));
        assert!(k.wants(EntityKind::Bee, false, false, Some(true)));
    }

    #[test]
    fn anger_is_only_known_for_some_mobs() {
        use EntityKind as K;
        assert_eq!(shows_anger(K::Enderman, Some(true), None, None), Some(true));
        assert_eq!(
            shows_anger(K::Enderman, Some(false), None, None),
            Some(false)
        );
        assert_eq!(shows_anger(K::Wolf, None, Some(40), None), Some(true));
        assert_eq!(shows_anger(K::Wolf, None, Some(0), None), Some(false));
        assert_eq!(shows_anger(K::Bee, None, None, Some(10)), Some(true));
        assert_eq!(
            shows_anger(K::IronGolem, Some(true), Some(9), Some(9)),
            None
        );
        assert_eq!(shows_anger(K::ZombifiedPiglin, None, None, None), None);
    }

    #[test]
    fn a_hit_holds_off_the_cooldown_plus_the_delay() {
        assert_eq!(hold_after_hit(12.5, 0), Duration::from_millis(625));
        assert_eq!(hold_after_hit(12.5, 10), Duration::from_millis(1125));
        assert_eq!(hold_after_hit(-1.0, 4), Duration::from_millis(200));
        assert!(sight(false, || unreachable!("no look when off")));
        assert!(sight(true, || true) && !sight(true, || false));
        let mut k = AutoKill {
            attack_delay_ticks: 201,
            ..AutoKill::default()
        };
        assert!(k.check().is_err());
        k.attack_delay_ticks = 200;
        assert!(k.check().is_ok());
        let d = AutoKill::default();
        assert!(!d.target_players && d.target_hostile && !d.target_neutral);
        assert!(d.weapon_switch && d.raycast && d.priority == Priority::Nearest);
    }

    #[test]
    fn a_totem_is_held_only_below_the_health_rule() {
        assert!(totem_wanted(0, 20.0), "0: always");
        assert!(totem_wanted(0, 1.0));
        assert!(totem_wanted(8, 7.5));
        assert!(!totem_wanted(8, 8.0), "below, not at");
        assert!(!totem_wanted(8, 20.0));
        let o = TotemOptions::default();
        assert!(o.health == 0 && !o.pop_alert && !o.no_totems_alert && !o.watches_pops());
        assert!(
            TotemOptions {
                health: 21,
                ..o.clone()
            }
            .check()
            .is_err()
        );
        assert!(
            TotemOptions {
                pop_alert: true,
                ..o
            }
            .watches_pops()
        );
    }

    #[test]
    fn better_armor_goes_on_from_the_inventory_only() {
        use ArmorMove::*;
        // nothing worn: shift-click the best in the inventory
        let s = slots_with(&[(10, ItemKind::IronHelmet), (11, ItemKind::DiamondHelmet)]);
        assert_eq!(armor_step(&s[..]), Some(Shift(11)));
        // an empty slot takes the piece for the next part too
        let s = slots_with(&[(5, ItemKind::DiamondHelmet), (20, ItemKind::IronBoots)]);
        assert_eq!(armor_step(&s[..]), Some(Shift(20)));
        // worn is as good or better: nothing
        let s = slots_with(&[
            (5, ItemKind::DiamondHelmet),
            (10, ItemKind::DiamondHelmet),
            (11, ItemKind::IronHelmet),
            (6, ItemKind::NetheriteChestplate),
            (12, ItemKind::DiamondChestplate),
        ]);
        assert_eq!(armor_step(&s[..]), None);
        // worse worn, better in the hotbar: a swap; in the main inventory:
        // to the hotbar first
        let s = slots_with(&[(7, ItemKind::IronLeggings), (40, ItemKind::DiamondLeggings)]);
        assert_eq!(armor_step(&s[..]), Some(Swap { worn: 7, hotbar: 4 }));
        let s = slots_with(&[
            (7, ItemKind::IronLeggings),
            (20, ItemKind::NetheriteLeggings),
        ]);
        assert_eq!(armor_step(&s[..]), Some(ToHotbar(20)));
        // an elytra is not replaced; the wrong part is no help
        let s = slots_with(&[(6, ItemKind::Elytra), (20, ItemKind::DiamondChestplate)]);
        assert_eq!(armor_step(&s[..]), None);
        let s = slots_with(&[(20, ItemKind::DiamondBoots), (8, ItemKind::LeatherBoots)]);
        assert_eq!(armor_step(&s[..]), Some(ToHotbar(20)));
        assert_eq!(armor_step(&vec![ItemStack::Empty; 46][..]), None);
    }

    #[test]
    fn afk_actions_fire_on_their_clock_and_start_quietly() {
        let cfg = AntiAfk {
            rotate: true,
            rotate_ticks: 100,
            jump: true,
            jump_ticks: 200,
            sneak: true,
            sneak_ticks: 100,
            ..AntiAfk::default()
        };
        let mut clock = AfkClock::default();
        let mut fired = (0, 0, 0, 0, 0);
        assert_eq!(
            clock.due(&cfg, 0, || 0),
            Afk::default(),
            "nothing at the start"
        );
        for tick in 1..=1000u64 {
            let a = clock.due(&cfg, tick, || tick.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            assert!(!a.walk, "walk is off");
            fired.0 += u32::from(a.rotate);
            fired.1 += u32::from(a.jump);
            fired.2 += u32::from(a.sneak);
            fired.3 += u32::from(a.unsneak);
        }
        // 80% to 120% of the delay: 100 ticks fit 8 to 12 times in 1000
        assert!((8..=12).contains(&fired.0), "{fired:?}");
        assert!((4..=6).contains(&fired.1), "{fired:?}");
        assert!(fired.2 >= 8 && fired.2.abs_diff(fired.3) <= 1, "{fired:?}");
        // every sneak lasts 10 ticks
        let mut clock = AfkClock::default();
        let mut start = None;
        for tick in 0..400u64 {
            let a = clock.due(&cfg, tick, || 0);
            if a.sneak {
                start = Some(tick);
            }
            if a.unsneak {
                assert_eq!(Some(tick), start.map(|t| t + SNEAK_TICKS));
            }
        }
        assert!(start.is_some());
        // off: nothing; the master switch also stops a running sneak's start
        let mut clock = AfkClock::default();
        let off = AntiAfk {
            enabled: false,
            ..cfg
        };
        assert!((0..500).all(|t| clock.due(&off, t, || 0) == Afk::default()));
    }

    #[test]
    fn afk_settings_are_checked() {
        let a = AntiAfk::default();
        assert!(a.enabled && a.swing && !a.rotate && !a.walk && !a.jump && !a.sneak);
        assert!(a.safe_walk && !a.only_in_liquid);
        assert!(a.check(86_400).is_ok());
        for bad in [
            r#"{"rotate_ticks": 9}"#,
            r#"{"walk_ticks": 1728001}"#,
            r#"{"every_s": 0}"#,
            r#"{"every_s": 86401}"#,
        ] {
            let a: AntiAfk = serde_json::from_str(bad).unwrap();
            assert!(a.check(86_400).is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<AntiAfk>(r#"{"walk_tick": 1}"#).is_err());
        assert!(may_jump(false, false) && may_jump(false, true));
        assert!(!may_jump(true, false) && may_jump(true, true));
    }

    #[test]
    fn a_walk_never_leaves_the_floor_the_level_or_the_radius() {
        let home = BlockPos::new(10, 64, 10);
        // a floor of 3x3 around home, nothing beyond
        let small = |p: BlockPos| (p.x - 10).abs() <= 1 && (p.z - 10).abs() <= 1;
        for roll in 0..200 {
            let t = walk_target(home, home, roll, small).expect("a spot on the floor");
            assert!(small(t) && t != home, "{t}");
        }
        // the only floor is the corner: a step only toward where it holds
        let corner = |p: BlockPos| p.x >= 10 && p.z >= 10 && p.x <= 11 && p.z <= 10;
        for roll in 0..200 {
            let t = walk_target(home, home, roll, corner).unwrap();
            assert_eq!(t, BlockPos::new(11, 64, 10));
        }
        // a hole between home and the far spot: nothing past it
        let hole = |p: BlockPos| p != BlockPos::new(11, 64, 10);
        for roll in 0..200 {
            let t = walk_target(home, home, roll, hole).unwrap();
            assert!(t.x <= 10, "no step through the hole at x=11: {t}");
        }
        // home itself not standable, or no floor at all: no walk
        assert_eq!(walk_target(home, home, 3, |_| false), None);
        assert_eq!(walk_target(home, home, 3, |p| p == home), None);
        // not at home's level (fallen or lifted): no walk
        assert_eq!(walk_target(home, home.down(1), 3, |_| true), None);
        // from a spot off home the way there and back must hold too
        let from = BlockPos::new(11, 64, 10);
        let gap = |p: BlockPos| p != BlockPos::new(10, 64, 10) && small(p);
        assert_eq!(walk_target(home, from, 3, gap), None, "home is a hole");
        // every spot is within two blocks, over many rolls
        let mut seen = HashSet::new();
        let wide = |p: BlockPos| (p.x - 10).abs() <= 2 && (p.z - 10).abs() <= 2;
        for roll in 0..50 {
            let t = walk_target(home, home, roll, wide).unwrap();
            let d = f64::from((t.x - 10).pow(2) + (t.z - 10).pow(2)).sqrt();
            assert!(d <= WALK_RADIUS && t != home && t.y == home.y, "{t}");
            seen.insert(t);
        }
        assert!(seen.len() > 8, "the roll picks among many: {}", seen.len());
    }

    #[test]
    fn action_times_are_jittered_by_a_fifth() {
        for roll in (0..2000u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15)) {
            let t = next_tick(1000, 100, roll);
            assert!((1080..1120).contains(&t), "{t}");
        }
        assert_eq!(next_tick(0, 10, 99), 8 + 99 % 4);
    }

    #[test]
    fn a_sneak_ends_when_asked_even_if_the_settings_changed() {
        let cfg = AntiAfk {
            sneak: true,
            sneak_ticks: 20,
            ..AntiAfk::default()
        };
        let mut clock = AfkClock::default();
        clock.due(&cfg, 0, || 0);
        let mut t = 1;
        while !clock.due(&cfg, t, || 0).sneak {
            t += 1;
        }
        // a setting changes: the clock forgets its times, not the sneak
        clock.reset();
        assert!(!clock.release(t + 1, false), "not over yet");
        assert!(
            clock.release(t + 2, true),
            "something else needs the bot up"
        );
        assert!(!clock.release(t + 3, true), "once");
        // it ends on time without anything else
        let mut clock = AfkClock::default();
        clock.due(&cfg, 0, || 0);
        let mut t = 1;
        while !clock.due(&cfg, t, || 0).sneak {
            t += 1;
        }
        assert!(!clock.release(t + SNEAK_TICKS - 1, false));
        assert!(clock.release(t + SNEAK_TICKS, false));
    }

    #[test]
    fn server_cooldown_sanitizes_nan_and_inf() {
        assert!(server_cooldown_s(f32::NAN, 20.0).is_finite());
        assert!(server_cooldown_s(f32::INFINITY, 20.0).is_finite());
        assert!(server_cooldown_s(12.5, f64::NAN).is_finite());
    }

    #[test]
    fn aim_point_hits_box_even_when_center_is_out_of_reach() {
        let eye = Vec3::new(0.0, 65.62, 0.0);
        let box_ = Aabb {
            min: Vec3::new(2.65, 63.0, -0.3),
            max: Vec3::new(3.25, 64.95, 0.3),
        };
        assert!(distance_to_box(eye, &box_) <= 3.0);
        let pt = aim_point(eye, &box_, 3.0);
        let dir = pt - eye;
        assert!(crosshair_on(eye, dir / dir.length(), 3.0, &box_).is_some());
    }

    #[test]
    fn aim_point_clear_falls_back_through_slit() {
        let eye = Vec3::new(0.5, 65.62, 0.5);
        let box_ = Aabb {
            min: Vec3::new(2.2, 64.0, 0.2),
            max: Vec3::new(2.8, 65.95, 0.8),
        };
        // Only the lower slit (y <= 64.5) is clear; center is blocked.
        let pt = aim_point_clear(eye, &box_, 3.0, true, |p| p.y <= 64.5).unwrap();
        assert!(pt.y <= 64.5, "expected lower slit aim point, got {pt:?}");
        // Only the upper slit (y >= 65.6) is clear.
        let pt = aim_point_clear(eye, &box_, 3.0, true, |p| p.y >= 65.6).unwrap();
        assert!(pt.y >= 65.6, "expected upper slit aim point, got {pt:?}");
        // Completely blocked returns None.
        assert!(aim_point_clear(eye, &box_, 3.0, true, |_| false).is_none());
    }

    #[test]
    fn walk_target_handles_extreme_home_without_overflow() {
        let home = BlockPos::new(i32::MAX, 64, i32::MIN);
        assert!(walk_target(home, home, 0, |_| true).is_some());
    }
}
