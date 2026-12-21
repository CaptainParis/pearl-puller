//! The bot's own supplies: pearls it drops to a player after pulling their
//! pearl (so they can stash a new one), and food it eats. Both come from a
//! supply barrel when the bot runs low.

use std::time::Duration;

use azalea::{
    BlockPos, entity::inventory::Inventory, prelude::*,
    protocol::packets::game::s_player_action::Action,
};
use azalea_inventory::{
    ItemStack,
    components::Food,
    operations::{SwapClick, ThrowClick},
};
use azalea_registry::builtin::ItemKind;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use uuid::Uuid;

use crate::act;

/// Player inventory menu slots: main inventory then hotbar.
pub(crate) const INVENTORY: std::ops::RangeInclusive<usize> = 9..=44;
const HOTBAR_START: usize = 36;
/// The hotbar slot food is moved to for eating, when none is in the hotbar.
const EAT_SLOT: u8 = 8;
/// The longest to wait for the food bar to go up. Eating takes 32 server
/// ticks: 1.6 s at 20 TPS, 6.4 s on a server down to 5.
const EAT_WAIT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SuppliesConfig {
    /// A barrel (or chest) to take pearls and food from. Without one the
    /// bot only uses what it carries.
    pub barrel: Option<BlockPos>,
    /// Restock pearls from the barrel below this many.
    pub keep_pearls: u32,
    /// Restock food from the barrel below this many items.
    pub keep_food: u32,
    /// Eat when the food bar (0 to 20) is below this. 0 never eats.
    pub eat_below: u32,
    /// Seconds between restock trips, so an empty barrel isn't visited
    /// over and over.
    pub restock_every_s: u64,
}

impl Default for SuppliesConfig {
    fn default() -> Self {
        Self {
            barrel: None,
            keep_pearls: 16,
            keep_food: 16,
            eat_below: 14,
            restock_every_s: 60,
        }
    }
}

pub fn is_pearl(item: &ItemStack) -> bool {
    item.kind() == ItemKind::EnderPearl
}

/// Food the bot will eat: anything with a food component except food that
/// hurts, teleports or is too valuable to eat as a snack.
pub fn is_food(item: &ItemStack) -> bool {
    const NEVER: [ItemKind; 8] = [
        ItemKind::ChorusFruit,
        ItemKind::RottenFlesh,
        ItemKind::SpiderEye,
        ItemKind::PoisonousPotato,
        ItemKind::Pufferfish,
        ItemKind::SuspiciousStew,
        ItemKind::GoldenApple,
        ItemKind::EnchantedGoldenApple,
    ];
    !item.is_empty() && !NEVER.contains(&item.kind()) && item.get_component::<Food>().is_some()
}

/// Slots read by index: a copy (a barrel, tests) or the live inventory menu.
pub trait Slots {
    fn at(&self, i: usize) -> Option<&ItemStack>;
}

impl Slots for [ItemStack] {
    fn at(&self, i: usize) -> Option<&ItemStack> {
        self.get(i)
    }
}

impl Slots for azalea_inventory::Menu {
    fn at(&self, i: usize) -> Option<&ItemStack> {
        self.slot(i)
    }
}

/// How many items in the inventory part of `slots` match.
pub fn count(slots: &(impl Slots + ?Sized), want: impl Fn(&ItemStack) -> bool) -> u32 {
    INVENTORY
        .filter_map(|i| slots.at(i))
        .filter(|s| want(s))
        .map(|s| s.count().max(0) as u32)
        .sum()
}

/// The inventory slot to use an item from: the hotbar first (no swap
/// needed), else the main inventory.
pub fn find(slots: &(impl Slots + ?Sized), want: impl Fn(&ItemStack) -> bool) -> Option<usize> {
    let hotbar = HOTBAR_START..=*INVENTORY.end();
    let main = *INVENTORY.start()..HOTBAR_START;
    hotbar.chain(main).find(|&i| slots.at(i).is_some_and(&want))
}

/// The barrel slots to shift-click so the bot has at least `want` pearls
/// and `want` food (whole stacks, so it may end up with more).
pub fn plan_take(
    barrel: &[ItemStack],
    (pearls, want_pearls): (u32, u32),
    (food, want_food): (u32, u32),
) -> Vec<usize> {
    let (mut pearls, mut food) = (pearls, food);
    let mut take = Vec::new();
    for (i, item) in barrel.iter().enumerate() {
        let n = item.count().max(0) as u32;
        if is_pearl(item) && pearls < want_pearls {
            pearls += n;
            take.push(i);
        } else if is_food(item) && food < want_food {
            food += n;
            take.push(i);
        }
    }
    take
}

/// `f` on the bot's player inventory menu (also while a container is open,
/// when `Client::menu` is the container's), read in place: no copy of the
/// slots. `f` must not touch the bot (the ECS is locked meanwhile).
pub fn with_inventory<R: Default>(bot: &Client, f: impl FnOnce(&azalea_inventory::Menu) -> R) -> R {
    bot.component::<Inventory>()
        .map(|inv| f(&inv.inventory_menu))
        .unwrap_or_default()
}

/// The inventory slot `find` picks, only while no container is open: a
/// click goes to the open menu, where these slot numbers are the
/// container's (a totem swap during a restock would take a barrel item).
pub fn slot_to_click(
    inv: &Inventory,
    find: impl FnOnce(&azalea_inventory::Menu) -> Option<usize>,
) -> Option<usize> {
    if inv.id != 0 {
        return None;
    }
    find(&inv.inventory_menu)
}

/// [`slot_to_click`] on the bot's inventory.
pub fn find_to_click(
    bot: &Client,
    find: impl FnOnce(&azalea_inventory::Menu) -> Option<usize>,
) -> Option<usize> {
    let inv = bot.component::<Inventory>().ok()?;
    slot_to_click(&inv, find)
}

pub fn pearls(bot: &Client) -> u32 {
    with_inventory(bot, |m| count(m, is_pearl))
}

/// Pearls and food carried.
pub fn counts(bot: &Client) -> (u32, u32) {
    with_inventory(bot, |m| (count(m, is_pearl), count(m, is_food)))
}

/// Whether the bot should eat now and has something to eat.
pub fn wants_to_eat(bot: &Client, cfg: &SuppliesConfig) -> bool {
    cfg.eat_below > 0
        && bot.hunger().is_ok_and(|h| h.food < cfg.eat_below)
        && find_to_click(bot, |m| find(m, is_food)).is_some()
}

/// Whether a trip to the barrel would help.
pub fn wants_restock(bot: &Client, cfg: &SuppliesConfig, drop_pearls: u32) -> bool {
    if cfg.barrel.is_none() {
        return false;
    }
    let needs_pearls = drop_pearls > 0;
    let needs_food = cfg.eat_below > 0;
    if !needs_pearls && !needs_food {
        return false;
    }
    let (pearls, food) = counts(bot);
    (needs_pearls && pearls < cfg.keep_pearls) || (needs_food && food < cfg.keep_food)
}

/// Eat one food item. Returns whether the food bar went up.
///
/// The item is used on nothing (`UseItem`), never on what the bot looks at:
/// after a pull that is the chamber's trapdoor, and a click on it would
/// flip it back. If this is cancelled halfway (an attach, a pull), or the
/// bar doesn't go up in time, the item is let go (`ReleaseUseItem`) so the
/// bot doesn't stay stuck eating.
pub async fn eat(bot: &Client) -> bool {
    let Some(slot) = find_to_click(bot, |m| find(m, is_food)) else {
        return false;
    };
    let hotbar = if slot >= HOTBAR_START {
        (slot - HOTBAR_START) as u8
    } else {
        if !act::stationary(bot) {
            return false;
        }
        // a click with the inventory open, closed again when `inv` drops
        let Ok(Some(inv)) = bot.open_inventory() else {
            return false;
        };
        inv.click(SwapClick {
            source_slot: slot as u16,
            target_slot: EAT_SLOT,
        });
        drop(inv);
        bot.wait_ticks(2).await;
        EAT_SLOT
    };
    let food = |bot: &Client| bot.hunger().map(|h| h.food).unwrap_or_default();
    let before = food(bot);
    bot.set_selected_hotbar_slot(hotbar);
    // the server must have the new slot before the item in it is used
    bot.wait_ticks(act::AIM_TICKS).await;
    if !act::use_item(bot) {
        return false;
    }
    let release = act::OnDrop::new(|| act::player_action(bot, Action::ReleaseUseItem));
    let mut min_food = before;
    let bar_went_up = async {
        loop {
            let now = food(bot);
            if now > min_food {
                break;
            }
            min_food = min_food.min(now);
            bot.wait_ticks(1).await;
        }
    };
    let ate = tokio::time::timeout(EAT_WAIT, bar_went_up).await.is_ok();
    if ate {
        // the server ended the meal itself: nothing to let go
        release.disarm();
    }
    ate
}

/// Drop up to `n` pearls toward the player with this UUID (standing where
/// their pulled pearl took them). Returns how many were dropped.
///
/// The pearls are thrown out of the open inventory, which is closed again
/// (`ContainerClose`) when this returns or is cancelled: clicks with no
/// close after them are something no vanilla client sends.
pub async fn drop_pearls(bot: &Client, player: Uuid, n: u32) -> u32 {
    if let Some(pos) = bot.entity_by_uuid(player).and_then(|e| e.position().ok()) {
        bot.look_at(pos.up(1.0));
        bot.wait_ticks(act::AIM_TICKS).await;
    }
    if !act::stationary(bot) {
        return 0;
    }
    let Ok(Some(inv)) = bot.open_inventory() else {
        return 0;
    };
    let mut dropped = 0;
    while dropped < n {
        let Some(slot) = find_to_click(bot, |m| find(m, is_pearl)) else {
            break;
        };
        inv.click(ThrowClick::Single { slot: slot as u16 });
        dropped += 1;
        bot.wait_ticks(2).await;
    }
    dropped
}

/// Walk to the barrel and take what's missing. Returns the pearls and
/// food the bot carries afterwards, or why it couldn't.
pub async fn restock(
    bot: &Client,
    cfg: &SuppliesConfig,
    want_pearls: u32,
    reach: f64,
    deadline: Instant,
) -> Result<(u32, u32), &'static str> {
    let Some(barrel) = cfg.barrel else {
        return Err("no barrel configured");
    };
    if !crate::pull::goto_near(bot, barrel, reach, deadline).await {
        return Err("couldn't reach the barrel");
    }
    // what the bot carries before it takes anything
    let (have_pearls, have_food) = counts(bot);
    // as a player opens it: look at it first, click once the server has the
    // look, and swing after the click
    act::aim_at_block(bot, barrel);
    bot.wait_ticks(act::AIM_TICKS).await;
    let Some(floor) = act::click_floor(bot) else {
        return Err("couldn't open the barrel");
    };
    let open = async {
        tokio::join!(
            bot.open_container_at(barrel),
            act::swing_after_click(bot, floor)
        )
        .0
    };
    let Ok(Ok(Some(handle))) = tokio::time::timeout_at(deadline, open).await else {
        return Err("couldn't open the barrel");
    };
    let Some(contents) = handle.contents() else {
        return Err("couldn't read the barrel");
    };
    let take = plan_take(
        &contents,
        (have_pearls, want_pearls),
        (have_food, if cfg.eat_below > 0 { cfg.keep_food } else { 0 }),
    );
    for slot in take {
        handle.shift_click(slot);
        bot.wait_ticks(2).await;
    }
    // closes it (dropping the handle is the close)
    drop(handle);
    // the inventory menu is back once the close went through
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(counts(bot))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack(kind: ItemKind, n: i32) -> ItemStack {
        ItemStack::new(kind, n)
    }

    #[test]
    fn food_rules() {
        assert!(is_food(&stack(ItemKind::Bread, 1)));
        assert!(is_food(&stack(ItemKind::CookedBeef, 3)));
        assert!(!is_food(&stack(ItemKind::ChorusFruit, 1)), "teleports");
        assert!(!is_food(&stack(ItemKind::RottenFlesh, 1)));
        assert!(!is_food(&stack(ItemKind::GoldenApple, 1)));
        assert!(!is_food(&stack(ItemKind::EnderPearl, 1)));
        assert!(!is_food(&ItemStack::Empty));
    }

    fn inventory_with(items: &[(usize, ItemKind, i32)]) -> Vec<ItemStack> {
        let mut slots = vec![ItemStack::Empty; 46];
        for &(i, kind, n) in items {
            slots[i] = stack(kind, n);
        }
        slots
    }

    #[test]
    fn counts_only_the_inventory_and_prefers_the_hotbar() {
        // slot 5 is armour: not counted
        let slots = inventory_with(&[
            (5, ItemKind::EnderPearl, 16),
            (10, ItemKind::EnderPearl, 4),
            (40, ItemKind::EnderPearl, 2),
            (12, ItemKind::Bread, 5),
        ]);
        assert_eq!(count(&slots[..], is_pearl), 6);
        assert_eq!(count(&slots[..], is_food), 5);
        assert_eq!(find(&slots[..], is_pearl), Some(40), "hotbar first");
        assert_eq!(find(&slots[..], is_food), Some(12));
        assert_eq!(find(&slots[..], |s| s.kind() == ItemKind::Stone), None);
    }

    #[test]
    fn takes_whole_stacks_until_enough() {
        let barrel = vec![
            stack(ItemKind::Stone, 64),
            stack(ItemKind::EnderPearl, 8),
            stack(ItemKind::Bread, 10),
            stack(ItemKind::EnderPearl, 16),
            stack(ItemKind::EnderPearl, 16),
            stack(ItemKind::Bread, 10),
            stack(ItemKind::RottenFlesh, 10),
        ];
        // 2 pearls and 0 food, want 16 of each
        assert_eq!(plan_take(&barrel, (2, 16), (0, 16)), [1, 2, 3, 5]);
        // enough of both: nothing
        assert!(plan_take(&barrel, (16, 16), (20, 16)).is_empty());
        // pearls off (want 0): food only
        assert_eq!(plan_take(&barrel, (0, 0), (0, 5)), [2]);
    }

    /// Slots are only picked for a click while no container is open: the
    /// click would go to the container's menu, whose slot numbers differ.
    #[test]
    fn no_slot_to_click_while_a_container_is_open() {
        let mut inv = Inventory::default();
        *inv.inventory_menu.slot_mut(20).unwrap() = stack(ItemKind::TotemOfUndying, 1);
        let totem = |m: &azalea_inventory::Menu| find(m, |s| s.kind() == ItemKind::TotemOfUndying);
        assert_eq!(slot_to_click(&inv, totem), Some(20));
        inv.id = 3;
        assert_eq!(slot_to_click(&inv, totem), None, "a barrel is open");
    }

    #[test]
    fn config_defaults_and_typos() {
        let c: SuppliesConfig = serde_json::from_str(r#"{"barrel": [1, 64, 2]}"#).unwrap();
        assert_eq!(c.barrel, Some(BlockPos::new(1, 64, 2)));
        assert_eq!((c.keep_pearls, c.keep_food, c.eat_below), (16, 16, 14));
        assert!(serde_json::from_str::<SuppliesConfig>(r#"{"typo": 1}"#).is_err());
    }
}
