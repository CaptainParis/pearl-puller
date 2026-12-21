//! What the bot does between pulls, after ShaysBot's modules: swing its arm
//! now and then so the server doesn't kick it as AFK, look at the nearest
//! player, keep a totem of undying in its offhand, and attack hostile mobs
//! in reach with its best weapon. Each is set in the config.

use std::time::Duration;

use azalea::{
    Vec3,
    core::aabb::Aabb,
    ecs::prelude::*,
    entity::{
        Dead, EntityKindComponent, LocalEntity, Position,
        dimensions::EntityDimensions,
        inventory::Inventory,
        metadata::{AbstractLiving, AbstractMonster, CustomName, Player},
        view_vector,
    },
    physics::clip::{BlockShapeType, ClipContext, FluidPickType, clip},
    prelude::*,
    protocol::packets::game::s_player_action::Action,
};
use azalea_inventory::{ItemStack, operations::SwapClick};
use azalea_registry::builtin::{EntityKind, ItemKind};
use serde::{Deserialize, Serialize};

use crate::{act, supplies};

/// Player inventory menu slots.
pub(crate) const OFFHAND: usize = 45;
const HOTBAR_START: usize = 36;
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
    pub enabled: bool,
    /// Seconds between arm swings while idle, give or take a fifth (a
    /// swing on the exact second, every time, is a bot's).
    pub every_s: u64,
}

impl Default for AntiAfk {
    fn default() -> Self {
        Self {
            enabled: true,
            every_s: 60,
        }
    }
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
    /// piglins. Empty means `["hostile"]`. Players are never attacked.
    pub mobs: Vec<String>,
    /// Leave mobs with a name tag alone (pets, a farm's named mobs).
    pub skip_named: bool,
    /// Wait for the server's own cooldown, not just the bot's: on a lagging
    /// server (2b2t at 10 TPS) the bot's 20 ticks a second run ahead, and a
    /// hit the bot thinks is charged lands weak.
    pub tps_adapt: bool,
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
}

impl Default for Targets {
    fn default() -> Self {
        Self {
            hostile: true,
            kinds: Vec::new(),
        }
    }
}

impl Targets {
    fn none() -> Self {
        Self {
            hostile: false,
            kinds: Vec::new(),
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
                .map_err(|()| format!("auto_kill.mobs: {m:?} is not an entity id"))?;
            if kind == EntityKind::Player {
                return Err("auto_kill.mobs: players are never attacked".into());
            }
            if !t.kinds.contains(&kind) {
                t.kinds.push(kind);
            }
        }
        Ok(t)
    }

    /// Whether a mob of `kind` (a monster or not) is a target.
    pub fn wants(&self, kind: EntityKind, monster: bool) -> bool {
        self.kinds.contains(&kind) || (self.hostile && monster && !NEUTRAL.contains(&kind))
    }
}

impl AutoKill {
    /// Checks `range` and parses `mobs`; called once when the config loads.
    pub fn check(&mut self) -> Result<(), String> {
        if !(self.range > 0.0 && self.range <= 6.0) {
            return Err("auto_kill.range must be over 0 and at most 6 blocks".into());
        }
        self.targets = Targets::parse(&self.mobs)?;
        Ok(())
    }

    /// Whether a mob is one to hit.
    pub fn wants(&self, kind: EntityKind, monster: bool, named: bool) -> bool {
        self.targets.wants(kind, monster) && !(self.skip_named && named)
    }

    /// How far the bot hits: `range`, but never past what vanilla reaches.
    pub fn reach(&self) -> f64 {
        self.range.min(ATTACK_REACH)
    }
}

/// Mobs that count as monsters but only fight back when attacked: not
/// part of `"hostile"` (list them by id to attack them).
const NEUTRAL: [EntityKind; 2] = [EntityKind::Enderman, EntityKind::ZombifiedPiglin];

/// Weapons, best first.
const WEAPONS: [ItemKind; 12] = [
    ItemKind::NetheriteSword,
    ItemKind::DiamondSword,
    ItemKind::NetheriteAxe,
    ItemKind::DiamondAxe,
    ItemKind::IronSword,
    ItemKind::IronAxe,
    ItemKind::StoneSword,
    ItemKind::StoneAxe,
    ItemKind::GoldenSword,
    ItemKind::WoodenSword,
    ItemKind::GoldenAxe,
    ItemKind::WoodenAxe,
];

/// The best weapon's inventory slot (hotbar preferred among equals).
pub fn best_weapon(slots: &(impl supplies::Slots + ?Sized)) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for slot in (HOTBAR_START..=*supplies::INVENTORY.end())
        .chain(*supplies::INVENTORY.start()..HOTBAR_START)
    {
        let Some(item) = slots.at(slot) else { continue };
        let Some(rank) = WEAPONS.iter().position(|w| *w == item.kind()) else {
            continue;
        };
        if best.is_none_or(|(r, _)| rank < r) {
            best = Some((rank, slot));
        }
    }
    best.map(|(_, slot)| slot)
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

/// Auto-totem between two calls.
#[derive(Default)]
pub struct Totem {
    /// Nothing before this tick (see [`TOTEM_SETTLE_TICKS`]).
    settle_until: u64,
    /// The hotbar slot chosen for the swap, and the tick it was chosen:
    /// the swap follows [`act::AIM_TICKS`] later, when the server has the
    /// slot.
    swapping: Option<(u8, u64)>,
}

impl Totem {
    #[cfg(test)]
    pub fn start_swap(&mut self) {
        self.swapping = Some((0, 0));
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
        return;
    }
    if totem
        .swapping
        .is_some_and(|(_, since)| tick < since + act::AIM_TICKS as u64)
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
            totem.swapping = Some((slot, tick));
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

/// The mob auto-kill is going for.
#[derive(Default)]
pub struct Attack {
    /// The mob and the tick the bot aimed at it.
    aimed: Option<(Entity, u64)>,
    /// A mob that was in reach but behind a block, and until when it is
    /// left alone: the bot would else turn to it again and again, and
    /// never get to eat or restock.
    blocked: Option<(Entity, u64)>,
    /// When the bot last hit.
    last_hit: Option<std::time::Instant>,
}

impl Attack {
    /// Whether a mob is being aimed at (the idle look must leave the
    /// bot's head alone meanwhile).
    pub fn aiming(&self) -> bool {
        self.aimed.is_some()
    }
}

/// Whether a hit now is a full one on the server too. The bot's cooldown
/// counts its own ticks, 20 a second; the server's counts server ticks, so
/// at `tps` under 20 it needs the cooldown's ticks at the server's rate.
fn charged(bot: &Client, kill: &AutoKill, attack: &Attack, tps: Option<f64>) -> bool {
    if bot.has_attack_cooldown() {
        return false;
    }
    let (true, Some(tps), Some(last)) = (kill.tps_adapt, tps, attack.last_hit) else {
        return true;
    };
    let delay = bot
        .component::<azalea::entity::Attributes>()
        .map(|a| azalea::attack::get_attack_strength_delay(&a))
        .unwrap_or(0.0);
    last.elapsed().as_secs_f64() >= server_cooldown_s(delay, tps)
}

/// Seconds the server needs for a cooldown of `delay` ticks at `tps`,
/// with a tick to spare (the estimate lags a change in TPS).
pub fn server_cooldown_s(delay: f32, tps: f64) -> f64 {
    (f64::from(delay) + 1.0) / tps.clamp(1.0, 20.0)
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

/// Whether nothing solid is between `eye` and `point`.
fn clear_line(bot: &Client, eye: Vec3, point: Vec3) -> bool {
    let Ok(world) = bot.world() else { return false };
    let world = world.read();
    let context = ClipContext {
        from: eye,
        to: point,
        block_shape_type: BlockShapeType::Outline,
        fluid_pick_type: FluidPickType::None,
    };
    clip(&world.chunks, context).miss
}

/// Hold the best weapon: a hotbar one by choosing its slot, one from the
/// main inventory by a click (only if `may_click`; else the bot fights with
/// what it holds).
fn hold_weapon(bot: &Client, may_click: bool) {
    let Some(slot) = supplies::find_to_click(bot, best_weapon) else {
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

/// The nearest wanted, non-blocked mob within reach.
fn nearest_target(
    bot: &Client,
    kill: &AutoKill,
    eye: Vec3,
    blocked: Option<(Entity, u64)>,
    tick: u64,
) -> Option<Entity> {
    // living entities only: attacking an item, an XP orb or an arrow gets
    // the bot kicked, and they never die, so a listed one would be hit
    // forever. Everything is decided in the one query, no lookups per mob.
    let near = bot.nearest_entity_by::<(
        Entity,
        &Position,
        &EntityDimensions,
        &EntityKindComponent,
        Has<AbstractMonster>,
        Option<&CustomName>,
    ), (
        With<AbstractLiving>,
        Without<Player>,
        Without<LocalEntity>,
        Without<Dead>,
    )>(
        |(entity, p, dimensions, kind, monster, name): (
            Entity,
            &Position,
            &EntityDimensions,
            &EntityKindComponent,
            bool,
            Option<&CustomName>,
        )| {
            !blocked.is_some_and(|(mob, until)| mob == entity && tick < until)
                && kill.wants(**kind, monster, name.is_some_and(|n| n.0.is_some()))
                && distance_to_box(eye, &dimensions.make_bounding_box(**p)) <= kill.reach()
        },
    );
    near.ok().flatten().map(|mob| mob.id())
}

/// One step of auto-kill, as a player fights: on a tick that `scan`s, pick
/// the nearest wanted mob in reach, hold the best weapon and look at the
/// middle of the mob; [`act::AIM_TICKS`] later, when the server has the look
/// and the slot, hit it if the crosshair is on it, in reach, with nothing
/// solid between. A mob that moved off the crosshair is aimed at again; one
/// behind a block is left alone for a while. Returns whether a mob is
/// being fought (aimed at or hit).
pub fn attack_nearest(
    bot: &Client,
    kill: &AutoKill,
    attack: &mut Attack,
    (tick, scan, may_click): (u64, bool, bool),
    tps: Option<f64>,
) -> bool {
    let Ok(eye) = bot.eye_position() else {
        attack.aimed = None;
        return false;
    };
    let aim = |attack: &mut Attack, target: Entity, on: &Aabb| {
        bot.look_at(on.get_center());
        attack.aimed = Some((target, tick));
    };
    let Some((target, aimed_at)) = attack.aimed else {
        if !scan || !charged(bot, kill, attack, tps) {
            return false;
        }
        let target = nearest_target(bot, kill, eye, attack.blocked, tick);
        let Some((target, on)) = target.and_then(|t| Some((t, target_box(bot, t)?))) else {
            return false;
        };
        hold_weapon(bot, may_click);
        aim(attack, target, &on);
        return true;
    };
    let on = target_box(bot, target).filter(|on| distance_to_box(eye, on) <= kill.reach());
    let Some(on) = on else {
        // dead, gone or out of reach
        attack.aimed = None;
        return false;
    };
    if tick < aimed_at + act::AIM_TICKS as u64 || !charged(bot, kill, attack, tps) {
        return true;
    }
    let view = bot.direction().map(view_vector);
    let hit = view
        .ok()
        .and_then(|view| crosshair_on(eye, view, kill.reach(), &on));
    match hit {
        Some(point) if clear_line(bot, eye, point) => {
            bot.attack(target);
            attack.last_hit = Some(std::time::Instant::now());
            attack.aimed = None;
        }
        // behind a block: leave it for a while
        Some(_) => {
            attack.aimed = None;
            attack.blocked = Some((target, tick + BLOCKED_TICKS));
            return false;
        }
        // it moved: aim again, hit on a later tick
        None => aim(attack, target, &on),
    }
    true
}

#[cfg(test)]
mod tests {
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
        assert!(hostile.wants(EntityKind::Zombie, true));
        assert!(
            !hostile.wants(EntityKind::ZombifiedPiglin, true),
            "neutral by default"
        );
        assert!(!hostile.wants(EntityKind::Enderman, true));
        assert!(!hostile.wants(EntityKind::Cow, false));
        // a gold farm: only zombified piglins
        let gold = t(&["zombified_piglin"]).unwrap();
        assert!(gold.wants(EntityKind::ZombifiedPiglin, true));
        assert!(!gold.wants(EntityKind::Zombie, true), "nothing else");
        let both = t(&["hostile", "minecraft:Zombified_Piglin", "zombified_piglin"]).unwrap();
        assert!(
            both.wants(EntityKind::ZombifiedPiglin, true) && both.wants(EntityKind::Skeleton, true)
        );
        assert_eq!(both.kinds.len(), 1);
        assert!(t(&["zombie_pigman"]).is_err());
        assert!(t(&["player"]).is_err());
        let mut k: AutoKill = serde_json::from_str(r#"{"enabled": true, "range": 7}"#).unwrap();
        assert!(k.check().is_err());
        let mut k: AutoKill = serde_json::from_str(r#"{"mobs": ["zombified_piglin"]}"#).unwrap();
        assert!(
            !k.wants(EntityKind::Zombie, true, false),
            "unchecked: attacks nothing, not every hostile mob"
        );
        k.check().unwrap();
        assert!(k.skip_named);
        assert!(k.wants(EntityKind::ZombifiedPiglin, true, false));
        assert!(
            !k.wants(EntityKind::ZombifiedPiglin, true, true),
            "name-tagged"
        );
        assert!(!k.wants(EntityKind::Zombie, true, false));
        k.skip_named = false;
        assert!(k.wants(EntityKind::ZombifiedPiglin, true, true));
        let mut k = AutoKill::default();
        assert!(k.wants(EntityKind::Zombie, true, false), "default: hostile");
        k.check().unwrap();
        assert!(k.wants(EntityKind::Zombie, true, false));
    }
}
