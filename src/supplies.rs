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
pub(crate) const HOTBAR_START: usize = 36;

/// Inventory slot indices with the hotbar first (no swap needed), then main inventory.
pub(crate) fn slots_hotbar_first() -> impl Iterator<Item = usize> {
    (HOTBAR_START..=*INVENTORY.end()).chain(*INVENTORY.start()..HOTBAR_START)
}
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
    /// Also eat when health (half hearts) is below this, if the food bar
    /// isn't full. 0 is off.
    pub eat_health: u32,
    /// Tell the admin when the bot should eat and has nothing it may eat.
    pub eat_warning: bool,
    /// Eat rotten flesh, spider eyes, poisonous potatoes, pufferfish and
    /// suspicious stew too.
    pub unsafe_food: bool,
    /// `all` food, only `food_list` (`whitelist`), or all but `food_list`.
    pub food_mode: FoodMode,
    /// Item ids for `food_mode`, like `"cooked_beef"`.
    pub food_list: Vec<String>,
    /// Seconds between restock trips, so an empty barrel isn't visited
    /// over and over.
    pub restock_every_s: u64,
    /// Parsed from `food_list` by [`SuppliesConfig::check`].
    #[serde(skip)]
    food_kinds: Vec<ItemKind>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FoodMode {
    #[default]
    All,
    Whitelist,
    Blacklist,
}

impl Default for SuppliesConfig {
    fn default() -> Self {
        Self {
            barrel: None,
            keep_pearls: 16,
            keep_food: 16,
            eat_below: 14,
            eat_health: 0,
            eat_warning: false,
            unsafe_food: false,
            food_mode: FoodMode::All,
            food_list: Vec::new(),
            restock_every_s: 60,
            food_kinds: Vec::new(),
        }
    }
}

/// Never eaten: it teleports.
const NEVER: [ItemKind; 1] = [ItemKind::ChorusFruit];
/// Too valuable to eat as a snack, unless `food_list` names it.
const VALUABLE: [ItemKind; 2] = [ItemKind::GoldenApple, ItemKind::EnchantedGoldenApple];
/// Food that hurts: eaten only with `unsafe_food` (or named in a whitelist).
const UNSAFE: [ItemKind; 5] = [
    ItemKind::RottenFlesh,
    ItemKind::SpiderEye,
    ItemKind::PoisonousPotato,
    ItemKind::Pufferfish,
    ItemKind::SuspiciousStew,
];

impl SuppliesConfig {
    /// Checks the eat levels and parses `food_list`; called once when the
    /// config loads.
    pub fn check(&mut self) -> Result<(), String> {
        if self.eat_below > 20 {
            return Err("supplies.eat_below must be 0 to 20 (the food bar has 20 points)".into());
        }
        if self.eat_health > 20 {
            return Err("supplies.eat_health must be 0 to 20 (half hearts)".into());
        }
        self.food_kinds.clear();
        for name in &self.food_list {
            let id = name.trim().to_ascii_lowercase();
            let kind: ItemKind = id
                .parse()
                .map_err(|()| format!("supplies.food_list: {name:?} is not an item id"))?;
            if !self.food_kinds.contains(&kind) {
                self.food_kinds.push(kind);
            }
        }
        Ok(())
    }

    /// Whether the bot may eat an item of `kind` (that is food).
    pub fn may_eat(&self, kind: ItemKind) -> bool {
        if NEVER.contains(&kind) {
            return false;
        }
        let listed = self.food_kinds.contains(&kind);
        match self.food_mode {
            FoodMode::Whitelist if !listed => return false,
            FoodMode::Blacklist if listed => return false,
            // named on purpose: no further say
            FoodMode::Whitelist => return true,
            _ => {}
        }
        !VALUABLE.contains(&kind) && (self.unsafe_food || !UNSAFE.contains(&kind))
    }

    /// Food the bot will eat or take from the barrel.
    pub fn is_food(&self, item: &ItemStack) -> bool {
        is_food(item) && self.may_eat(item.kind())
    }
}

/// Whether the bot should eat at `food` (0 to 20) and `hp` (half hearts).
/// A full bar can't eat.
pub fn hungry(cfg: &SuppliesConfig, food: u32, hp: f32) -> bool {
    food < 20
        && ((cfg.eat_below > 0 && food < cfg.eat_below)
            || (cfg.eat_health > 0 && hp < cfg.eat_health as f32))
}

pub fn is_pearl(item: &ItemStack) -> bool {
    !item.is_empty() && item.kind() == ItemKind::EnderPearl
}

/// Anything with a food component: [`SuppliesConfig::is_food`] says which
/// of it the bot eats.
pub fn is_food(item: &ItemStack) -> bool {
    !item.is_empty() && item.get_component::<Food>().is_some()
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
        .fold(0u32, u32::saturating_add)
}

/// The inventory slot to use an item from: the hotbar first (no swap
/// needed), else the main inventory.
pub fn find(slots: &(impl Slots + ?Sized), want: impl Fn(&ItemStack) -> bool) -> Option<usize> {
    slots_hotbar_first().find(|&i| slots.at(i).is_some_and(&want))
}

/// The barrel slots to shift-click so the bot has at least `want` pearls
/// and `want` food (whole stacks, so it may end up with more).
pub fn plan_take(
    barrel: &[ItemStack],
    (pearls, want_pearls): (u32, u32),
    (food, want_food): (u32, u32),
    is_food: impl Fn(&ItemStack) -> bool,
) -> Vec<usize> {
    let (mut pearls, mut food) = (pearls, food);
    let mut take = Vec::new();
    for (i, item) in barrel.iter().enumerate() {
        let n = item.count().max(0) as u32;
        if is_pearl(item) && pearls < want_pearls {
            pearls = pearls.saturating_add(n);
            take.push(i);
        } else if is_food(item) && food < want_food {
            food = food.saturating_add(n);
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
pub fn counts(bot: &Client, cfg: &SuppliesConfig) -> (u32, u32) {
    with_inventory(bot, |m| (count(m, is_pearl), count(m, |s| cfg.is_food(s))))
}

/// Whether the bot should eat now.
#[derive(Debug, PartialEq, Eq)]
pub enum Need {
    No,
    /// Hungry, with something to eat.
    Food,
    /// Hungry, with nothing it may eat (at this food level).
    NoFood(u32),
}

/// Whether the bot should eat now and has something to eat.
pub fn eat_need(bot: &Client, cfg: &SuppliesConfig) -> Need {
    let (Ok(h), Ok(hp)) = (bot.hunger(), bot.health()) else {
        return Need::No;
    };
    if !hungry(cfg, h.food, hp) {
        return Need::No;
    }
    // a container is open: the slots are its, and a meal would fail
    let Ok(inv) = bot.component::<Inventory>() else {
        return Need::No;
    };
    if inv.id != 0 {
        return Need::No;
    }
    if find(&*inv.inventory_menu, |s| cfg.is_food(s)).is_some() {
        Need::Food
    } else {
        Need::NoFood(h.food)
    }
}

/// Whether a trip to the barrel would help.
pub fn wants_restock(bot: &Client, cfg: &SuppliesConfig, drop_pearls: u32) -> bool {
    if cfg.barrel.is_none() {
        return false;
    }
    let needs_pearls = drop_pearls > 0;
    let needs_food = cfg.eat_below > 0 || cfg.eat_health > 0;
    if !needs_pearls && !needs_food {
        return false;
    }
    let (pearls, food) = counts(bot, cfg);
    (needs_pearls && pearls < cfg.keep_pearls) || (needs_food && food < cfg.keep_food)
}

/// Eat one food item. Returns whether the food bar went up.
///
/// The item is used on nothing (`UseItem`), never on what the bot looks at:
/// after a pull that is the chamber's trapdoor, and a click on it would
/// flip it back. If this is cancelled halfway (an attach, a pull), or the
/// bar doesn't go up in time, the item is let go (`ReleaseUseItem`) so the
/// bot doesn't stay stuck eating.
pub async fn eat(bot: &Client, cfg: &SuppliesConfig) -> bool {
    let Some(slot) = find_to_click(bot, |m| find(m, |s| cfg.is_food(s))) else {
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
    let Ok(before) = bot.hunger().map(|h| h.food) else {
        return false;
    };
    bot.set_selected_hotbar_slot(hotbar);
    // the server must have the new slot before the item in it is used
    bot.wait_ticks(act::AIM_TICKS).await;
    if !bot.logged_in()
        || !with_inventory(bot, |m| {
            m.slot(HOTBAR_START + usize::from(hotbar))
                .is_some_and(|s| cfg.is_food(s))
        })
    {
        return false;
    }
    if !act::use_item(bot) {
        return false;
    }
    let release = act::OnDrop::new(|| act::player_action(bot, Action::ReleaseUseItem));
    let mut min_food = before;
    let bar_went_up = async {
        loop {
            if !bot.logged_in() {
                return false;
            }
            let Ok(now) = bot.hunger().map(|h| h.food) else {
                return false;
            };
            if now > min_food {
                return true;
            }
            min_food = min_food.min(now);
            bot.wait_ticks(1).await;
        }
    };
    let ate = matches!(tokio::time::timeout(EAT_WAIT, bar_went_up).await, Ok(true));
    if ate || !bot.logged_in() {
        // the server ended the meal itself (or dropped us): nothing to let go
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
        if !bot.logged_in() {
            break;
        }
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
    let (have_pearls, have_food) = counts(bot, cfg);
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
        (
            have_food,
            if cfg.eat_below > 0 || cfg.eat_health > 0 {
                cfg.keep_food
            } else {
                0
            },
        ),
        |s| cfg.is_food(s),
    );
    for slot in take {
        handle.shift_click(slot);
        bot.wait_ticks(2).await;
    }
    // closes it (dropping the handle is the close)
    drop(handle);
    // the inventory menu is back once the close went through
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(counts(bot, cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack(kind: ItemKind, n: i32) -> ItemStack {
        ItemStack::new(kind, n)
    }

    fn checked(json: &str) -> SuppliesConfig {
        let mut c: SuppliesConfig = serde_json::from_str(json).unwrap();
        c.check().unwrap();
        c
    }

    #[test]
    fn food_rules() {
        let c = checked("{}");
        let food = |kind| c.is_food(&stack(kind, 1));
        assert!(food(ItemKind::Bread));
        assert!(c.is_food(&stack(ItemKind::CookedBeef, 3)));
        assert!(!food(ItemKind::ChorusFruit), "teleports");
        assert!(!food(ItemKind::RottenFlesh));
        assert!(!food(ItemKind::GoldenApple));
        assert!(!food(ItemKind::EnderPearl));
        assert!(!c.is_food(&ItemStack::Empty));
    }

    #[test]
    fn unsafe_food_needs_the_switch() {
        let off = checked("{}");
        let on = checked(r#"{"unsafe_food": true}"#);
        for kind in [
            ItemKind::RottenFlesh,
            ItemKind::SpiderEye,
            ItemKind::PoisonousPotato,
            ItemKind::Pufferfish,
            ItemKind::SuspiciousStew,
        ] {
            assert!(!off.is_food(&stack(kind, 1)), "{kind:?}");
            assert!(on.is_food(&stack(kind, 1)), "{kind:?}");
        }
        // raw chicken is eaten without the switch
        assert!(off.is_food(&stack(ItemKind::Chicken, 1)));
        // gold apples and chorus fruit stay out either way
        for kind in [
            ItemKind::GoldenApple,
            ItemKind::EnchantedGoldenApple,
            ItemKind::ChorusFruit,
        ] {
            assert!(!on.is_food(&stack(kind, 1)), "{kind:?}");
        }
    }

    #[test]
    fn food_modes_and_lists() {
        let beef = stack(ItemKind::CookedBeef, 1);
        let bread = stack(ItemKind::Bread, 1);
        let gap = stack(ItemKind::GoldenApple, 1);
        let white = checked(
            r#"{"food_mode": "whitelist", "food_list": ["cooked_beef", "Minecraft:Golden_Apple"]}"#,
        );
        assert!(white.is_food(&beef) && !white.is_food(&bread));
        assert!(white.is_food(&gap), "named on purpose");
        let black = checked(r#"{"food_mode": "blacklist", "food_list": ["cooked_beef"]}"#);
        assert!(!black.is_food(&beef) && black.is_food(&bread));
        assert!(!black.is_food(&gap));
        // a list says nothing in `all`; an empty whitelist eats nothing
        let all = checked(r#"{"food_list": ["cooked_beef"]}"#);
        assert!(all.is_food(&beef) && all.is_food(&bread));
        let none = checked(r#"{"food_mode": "whitelist"}"#);
        assert!(!none.is_food(&bread));
        let mut bad: SuppliesConfig = serde_json::from_str(r#"{"food_list": ["bred"]}"#).unwrap();
        assert!(bad.check().unwrap_err().contains("food_list"));
        assert!(serde_json::from_str::<SuppliesConfig>(r#"{"food_mode": "x"}"#).is_err());
    }

    #[test]
    fn hunger_and_health_make_the_bot_eat() {
        let c = checked("{}");
        assert!(hungry(&c, 13, 20.0) && !hungry(&c, 14, 20.0));
        // health is off by default: a wounded bot with a full-ish bar waits
        assert!(!hungry(&c, 17, 4.0));
        let h = checked(r#"{"eat_health": 10}"#);
        assert!(hungry(&h, 17, 9.0) && !hungry(&h, 17, 10.0));
        assert!(!hungry(&h, 20, 1.0), "a full bar can't eat");
        let never = checked(r#"{"eat_below": 0}"#);
        assert!(!hungry(&never, 0, 20.0));
        let mut over: SuppliesConfig = serde_json::from_str(r#"{"eat_health": 21}"#).unwrap();
        assert!(over.check().is_err());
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
        let c = checked("{}");
        let food = |s: &ItemStack| c.is_food(s);
        assert_eq!(plan_take(&barrel, (2, 16), (0, 16), food), [1, 2, 3, 5]);
        // enough of both: nothing
        assert!(plan_take(&barrel, (16, 16), (20, 16), food).is_empty());
        // pearls off (want 0): food only
        assert_eq!(plan_take(&barrel, (0, 0), (0, 5), food), [2]);
        // food the bot won't eat stays in the barrel
        let beef = checked(r#"{"food_mode": "blacklist", "food_list": ["bread"]}"#);
        let barrel = vec![stack(ItemKind::Bread, 10), stack(ItemKind::CookedBeef, 10)];
        let take = plan_take(&barrel, (0, 0), (0, 5), |s| beef.is_food(s));
        assert_eq!(take, [1]);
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

    #[test]
    fn huge_counts_saturate_and_empty_pearl_is_ignored() {
        let slots = inventory_with(&[
            (10, ItemKind::EnderPearl, i32::MAX),
            (11, ItemKind::EnderPearl, i32::MAX),
            (12, ItemKind::EnderPearl, i32::MAX),
        ]);
        assert_eq!(count(&slots[..], is_pearl), u32::MAX);
        let take = plan_take(&slots[10..13], (0, u32::MAX), (0, 0), |_| false);
        assert_eq!(take, [0, 1, 2]);
        let zero = ItemStack::new(ItemKind::EnderPearl, 0);
        assert!(!is_pearl(&zero));
    }

    #[test]
    fn food_checks_bounds_dups_chorus_and_nan() {
        let mut over: SuppliesConfig = serde_json::from_str(r#"{"eat_below": 21}"#).unwrap();
        assert!(over.check().is_err());
        let dup = checked(r#"{"food_mode": "whitelist", "food_list": ["bread", "minecraft:bread"]}"#);
        assert_eq!(dup.food_kinds.len(), 1);
        let chorus = checked(r#"{"food_mode": "whitelist", "food_list": ["chorus_fruit"]}"#);
        assert!(!chorus.is_food(&stack(ItemKind::ChorusFruit, 1)));
        let hp_only = checked(r#"{"eat_below": 0, "eat_health": 10}"#);
        assert!(!hungry(&hp_only, 15, f32::NAN));
    }
}
