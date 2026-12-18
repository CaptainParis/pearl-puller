//! What the bot does between pulls, after ShaysBot's modules: swing its arm
//! now and then so the server doesn't kick it as AFK, look at the nearest
//! player, keep a totem of undying in its offhand, and attack hostile mobs
//! in reach with its best weapon. Each is set in the config.

use azalea::{
    ecs::prelude::*,
    entity::{
        Dead, EntityKindComponent, LocalEntity, Position,
        metadata::{AbstractLiving, AbstractMonster, CustomName, Player},
    },
    prelude::*,
    protocol::packets::game::ServerboundSwing,
};
use azalea_inventory::{ItemStack, operations::SwapClick};
use azalea_registry::builtin::{EntityKind, ItemKind};
use serde::Deserialize;

use crate::supplies;

/// Player inventory menu slots.
const OFFHAND: usize = 45;
const HOTBAR_START: usize = 36;
/// The swap target that means the offhand.
const OFFHAND_SWAP: u8 = 40;
/// The hotbar slot a weapon from the main inventory is moved to.
const WEAPON_SLOT: u8 = 0;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AntiAfk {
    pub enabled: bool,
    /// Seconds between arm swings while idle.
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

#[derive(Clone, Debug, Deserialize, PartialEq)]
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

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AutoKill {
    /// Off by default: attacking draws attention.
    pub enabled: bool,
    /// Blocks from the bot's eyes to the mob's feet. Vanilla reach is 3;
    /// at most 6.
    pub range: f64,
    /// What to attack: entity ids like `"zombified_piglin"` (a gold farm)
    /// and `"hostile"` for every hostile mob except endermen and zombified
    /// piglins. Empty means `["hostile"]`. Players are never attacked.
    pub mobs: Vec<String>,
    /// Leave mobs with a name tag alone (pets, a farm's named mobs).
    pub skip_named: bool,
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

pub fn swing(bot: &Client) {
    bot.write_packet(ServerboundSwing {
        hand: azalea::protocol::packets::game::s_interact::InteractionHand::MainHand,
    });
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

/// Swap a totem into the offhand if it holds none and the inventory has one.
pub fn equip_totem(bot: &Client) {
    let is_totem = |s: &ItemStack| s.kind() == ItemKind::TotemOfUndying;
    let slot = supplies::find_to_click(bot, |m| {
        if m.slot(OFFHAND).is_some_and(is_totem) {
            None
        } else {
            supplies::find(m, is_totem)
        }
    });
    if let Some(slot) = slot
        && let Ok(inv) = bot.get_inventory()
    {
        inv.click(SwapClick {
            source_slot: slot as u16,
            target_slot: OFFHAND_SWAP,
        });
    }
}

/// Hit the nearest wanted mob in range with the best weapon. Returns
/// whether it attacked.
pub fn attack_nearest(bot: &Client, kill: &AutoKill) -> bool {
    if bot.has_attack_cooldown() {
        return false;
    }
    let Ok(me) = bot.eye_position() else {
        return false;
    };
    // living entities only: attacking an item, an XP orb or an arrow gets
    // the bot kicked, and they never die, so a listed one would be hit
    // forever. Everything is decided in the one query, no lookups per mob.
    let near = bot.nearest_entity_by::<(
        &Position,
        &EntityKindComponent,
        Has<AbstractMonster>,
        Option<&CustomName>,
    ), (
        With<AbstractLiving>,
        Without<Player>,
        Without<LocalEntity>,
        Without<Dead>,
    )>(
        |(p, kind, monster, name): (&Position, &EntityKindComponent, bool, Option<&CustomName>)| {
            kill.wants(**kind, monster, name.is_some_and(|n| n.0.is_some()))
                && me.distance_to(**p) <= kill.range
        },
    );
    let Some(target) = near.ok().flatten() else {
        return false;
    };
    if let Some(slot) = supplies::find_to_click(bot, best_weapon) {
        let hotbar = if slot >= HOTBAR_START {
            (slot - HOTBAR_START) as u8
        } else {
            if let Ok(inv) = bot.get_inventory() {
                inv.click(SwapClick {
                    source_slot: slot as u16,
                    target_slot: WEAPON_SLOT,
                });
            }
            WEAPON_SLOT
        };
        bot.set_selected_hotbar_slot(hotbar);
    }
    if let Ok(pos) = target.position() {
        bot.look_at(pos.up(1.0));
    }
    target.attack();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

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
