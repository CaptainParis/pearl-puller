//! The bot's hands in a simulated game (Dripleaf's own test client): what
//! goes out to the server, in which order and in which tick, when the code
//! in `act`, `idle` and `packets` runs. These are the packets an anti-cheat
//! sees.

use std::sync::Arc;

use azalea::{
    BlockPos, Client, Vec3,
    block::BlockState,
    core::{direction::Direction, position::ChunkPos},
    entity::{LookDirection, Position, inventory::Inventory},
    interact::pick::HitResultComponent,
    protocol::packets::{
        ConnectionProtocol,
        game::{
            ClientboundBlockUpdate, ClientboundSetTime, ServerboundGamePacket,
            s_interact::{ActionType, InteractionHand},
            s_player_action::Action,
        },
    },
    registry::builtin::{BlockKind, EntityKind, ItemKind},
    test_utils::prelude::*,
};
use azalea_inventory::ItemStack;
use parking_lot::{Mutex, RwLock};
use uuid::Uuid;

use crate::{act, idle, packets, pull::ServerView};

/// The block in front of the player's eyes, two blocks east.
const FRONT: BlockPos = BlockPos::new(2, 65, 0);

struct Game {
    sim: Simulation,
    sent: SentPackets,
}

/// A player in a game with the bot's own plugins, standing on a floor and
/// looking east at [`FRONT`] (air until a test puts a block there).
fn game() -> Game {
    let mut sim = Simulation::new(ConnectionProtocol::Game);
    sim.app
        .add_plugins((azalea::bot::DefaultBotPlugins, packets::PickOnTicks));
    let sent = SentPackets::new(&mut sim);
    sim.receive_packet(default_login_packet());
    sim.receive_packet(make_basic_empty_chunk(ChunkPos::new(0, 0), (384 + 64) / 16));
    sim.tick();
    let mut game = Game { sim, sent };
    for x in 0..3 {
        for z in 0..3 {
            game.set_block(BlockPos::new(x, 63, z), BlockKind::Stone.into());
        }
    }
    game.pose(LookDirection::new(-90., 0.));
    game.ticks(5);
    game.sent.clear();
    game
}

impl Game {
    fn set_block(&mut self, pos: BlockPos, block_state: BlockState) {
        self.sim
            .receive_packet(ClientboundBlockUpdate { pos, block_state });
    }

    fn pose(&mut self, look: LookDirection) {
        let stand = Vec3::new(0.5, 64., 0.5);
        self.sim
            .with_component_mut::<Position>(|p| *p = Position::new(stand));
        self.sim.with_component_mut::<LookDirection>(|l| *l = look);
    }

    fn ticks(&mut self, n: usize) {
        for _ in 0..n {
            self.sim.tick();
        }
    }

    /// Run `f` with a [`Client`] for the simulated player, as the bot's
    /// tasks have one. The app's world is lent to it meanwhile.
    fn bot<R>(&mut self, f: impl FnOnce(&Client) -> R) -> R {
        let world = std::mem::take(self.sim.app.world_mut());
        let ecs = Arc::new(RwLock::new(world));
        let out = f(&Client::new(self.sim.entity, ecs.clone()));
        *self.sim.app.world_mut() = std::mem::take(&mut *ecs.write());
        out
    }

    /// Everything sent since the last call, in order.
    fn sent(&mut self) -> Vec<ServerboundGamePacket> {
        self.sent.list.lock().drain(..).collect()
    }

    /// What the crosshair is on: the block's position, or `None` on a miss.
    fn looking_at(&self) -> Option<BlockPos> {
        match &*self.sim.component::<HitResultComponent>() {
            azalea::core::hit_result::HitResult::Block(hit) if !hit.miss => Some(hit.block_pos),
            _ => None,
        }
    }
}

fn position<T>(
    sent: &[ServerboundGamePacket],
    f: impl Fn(&ServerboundGamePacket) -> Option<T>,
) -> Option<(usize, T)> {
    sent.iter().enumerate().find_map(|(i, p)| Some((i, f(p)?)))
}

fn clicks(sent: &[ServerboundGamePacket]) -> usize {
    let click = |p: &&ServerboundGamePacket| matches!(p, ServerboundGamePacket::ContainerClick(_));
    sent.iter().filter(click).count()
}

/// Eating must never click what the bot looks at. After a pull that is the
/// chamber's trapdoor: `Client::start_use_item` sends `UseItemOn` for it
/// (the trapdoor flips back, and the server may not start the meal at
/// all). `act::use_item` sends `UseItem`, whatever is under the crosshair.
#[test]
fn eating_uses_the_item_not_the_block_in_front() {
    let mut game = game();
    game.set_block(FRONT, BlockKind::Stone.into());
    game.ticks(2);
    assert_eq!(
        game.looking_at(),
        Some(FRONT),
        "the crosshair is on a block"
    );
    // what azalea does by itself: a click on that block
    game.bot(|bot| bot.start_use_item());
    game.ticks(2);
    let sent = game.sent();
    let on_block = position(&sent, |p| match p {
        ServerboundGamePacket::UseItemOn(p) => Some(p.block_hit.block_pos),
        _ => None,
    });
    assert_eq!(on_block.map(|(_, pos)| pos), Some(FRONT), "{sent:?}");
    // what the bot does to eat
    let floor = game.bot(act::click_floor).unwrap();
    assert!(game.bot(act::use_item));
    game.ticks(2);
    let sent = game.sent();
    let used: Vec<_> = sent
        .iter()
        .filter_map(|p| match p {
            ServerboundGamePacket::UseItem(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(used.len(), 1, "{sent:?}");
    assert_eq!(used[0].hand, InteractionHand::MainHand);
    assert_eq!(used[0].seq, floor + 1, "the next sequence, used once");
    assert_eq!(
        (used[0].y_rot, used[0].x_rot),
        (-90., 0.),
        "the look it has"
    );
    let on_block = |p: &ServerboundGamePacket| matches!(p, ServerboundGamePacket::UseItemOn(_));
    assert!(!sent.iter().any(on_block), "nothing was clicked: {sent:?}");
    // the sequence is shared with azalea's own clicks: none is used twice
    assert_eq!(game.bot(act::click_floor), Some(floor + 1));
}

/// Actions that name no block go out as vanilla sends them: zero position,
/// facing down, sequence 0. A cut-short meal is let go this way.
#[test]
fn player_actions_and_swings_are_vanillas() {
    let mut game = game();
    game.bot(|bot| {
        act::player_action(bot, Action::ReleaseUseItem);
        act::swing(bot);
    });
    game.ticks(1);
    let sent = game.sent();
    let action = position(&sent, |p| match p {
        ServerboundGamePacket::PlayerAction(p) => Some(p.clone()),
        _ => None,
    });
    let (at, action) = action.expect("the release went out");
    assert_eq!(action.action, Action::ReleaseUseItem);
    assert_eq!(
        (action.pos, action.direction, action.seq),
        (BlockPos::default(), Direction::Down, 0)
    );
    let swing = position(&sent, |p| match p {
        ServerboundGamePacket::Swing(p) => Some(p.hand),
        _ => None,
    });
    let (swung_at, hand) = swing.expect("the swing went out");
    assert_eq!(hand, InteractionHand::MainHand);
    assert!(swung_at > at, "in the order they were made");
}

/// A click on a block as a player makes it: the look reaches the server
/// first (a tick's movement packet), then the click, then the swing. The
/// bot stops sneaking before it (a sneaking player uses the item in hand,
/// not the block).
#[test]
fn a_click_comes_after_its_look_and_before_its_swing() {
    let mut game = game();
    game.set_block(FRONT, BlockKind::Stone.into());
    // looking south, away from the block, and sneaking
    game.pose(LookDirection::new(0., 0.));
    game.bot(|bot| bot.set_crouching(true).unwrap());
    game.ticks(3);
    assert_ne!(game.looking_at(), Some(FRONT));
    game.sent();

    game.bot(|bot| act::aim_at_block(bot, FRONT));
    assert!(!game.bot(|bot| bot.crouching()));
    game.ticks(act::AIM_TICKS);
    let sent = game.sent();
    let looked = position(&sent, |p| match p {
        ServerboundGamePacket::MovePlayerRot(p) => Some(p.look_direction),
        ServerboundGamePacket::MovePlayerPosRot(p) => Some(p.look_direction),
        _ => None,
    });
    let (_, look) = looked.expect("the look went to the server");
    assert!((look.y_rot() + 90.).abs() < 1., "east: {look:?}");
    let on_block = |p: &ServerboundGamePacket| matches!(p, ServerboundGamePacket::UseItemOn(_));
    assert!(!sent.iter().any(on_block), "no click yet");
    assert_eq!(game.looking_at(), Some(FRONT), "the crosshair is on it now");

    let floor = game.bot(act::click_floor).unwrap();
    game.bot(|bot| bot.block_interact(FRONT));
    assert!(
        !game.bot(|bot| act::click_sent(bot, floor)),
        "not before a tick"
    );
    game.ticks(1);
    assert!(game.bot(|bot| act::click_sent(bot, floor)));
    game.bot(act::swing);
    game.ticks(1);
    let sent = game.sent();
    let click = position(&sent, |p| match p {
        ServerboundGamePacket::UseItemOn(p) => Some(p.clone()),
        _ => None,
    });
    let (clicked_at, click) = click.expect("the click went out");
    assert_eq!(click.block_hit.block_pos, FRONT);
    assert_eq!(click.seq, floor + 1);
    // the real crosshair hit, on the face toward the player
    assert_eq!(click.block_hit.direction, Direction::West);
    let swing = position(&sent, |p| {
        matches!(p, ServerboundGamePacket::Swing(_)).then_some(())
    });
    assert!(swing.is_some_and(|(at, ())| at > clicked_at), "{sent:?}");
}

/// The look goes for the middle of the block's shape: a closed trapdoor is
/// a thin slab at the bottom of its block, and a look at the block's
/// middle passes over it (the click would then carry a made-up hit).
#[test]
fn a_trapdoor_is_aimed_at_where_it_is() {
    let mut game = game();
    // level with the feet, one block east: a closed bottom trapdoor
    let trapdoor = BlockPos::new(1, 64, 0);
    game.set_block(trapdoor, BlockKind::OakTrapdoor.into());
    game.ticks(1);
    game.bot(|bot| act::aim_at_block(bot, trapdoor));
    game.ticks(act::AIM_TICKS);
    assert_eq!(game.looking_at(), Some(trapdoor));
}

fn totem() -> ItemStack {
    ItemStack::new(ItemKind::TotemOfUndying, 1)
}

/// A totem in the hotbar gets to the offhand the way a player's does on
/// the move: hold its slot, then the swap-hands key. No inventory click.
#[test]
fn a_hotbar_totem_is_swapped_in_without_a_click() {
    let mut game = game();
    game.sim.with_component_mut::<Inventory>(|inv| {
        *inv.inventory_menu.slot_mut(38).unwrap() = totem();
    });
    let mut state = idle::Totem::default();
    game.bot(|bot| idle::equip_totem(bot, &mut state, 0, false));
    game.ticks(2);
    let sent = game.sent();
    let held = position(&sent, |p| match p {
        ServerboundGamePacket::SetCarriedItem(p) => Some(p.slot),
        _ => None,
    });
    assert_eq!(held.map(|(_, slot)| slot), Some(2), "{sent:?}");
    let swap = |p: &ServerboundGamePacket| matches!(p, ServerboundGamePacket::PlayerAction(_));
    assert!(!sent.iter().any(swap), "the swap waits for the slot");
    assert!(
        state.swapping(),
        "nothing else may change the slot meanwhile"
    );
    // called every tick now: too early, then the swap
    game.bot(|bot| idle::equip_totem(bot, &mut state, 1, false));
    game.ticks(1);
    assert!(!game.sent().iter().any(swap));
    game.bot(|bot| idle::equip_totem(bot, &mut state, act::AIM_TICKS as u64, false));
    assert!(!state.swapping());
    game.ticks(1);
    let sent = game.sent();
    let swapped = position(&sent, |p| match p {
        ServerboundGamePacket::PlayerAction(p) => Some(p.action),
        _ => None,
    });
    assert_eq!(swapped.map(|(_, a)| a), Some(Action::SwapItemWithOffhand));
    // the server's answer takes a moment: nothing more meanwhile
    game.bot(|bot| idle::equip_totem(bot, &mut state, 20, true));
    game.ticks(1);
    assert_eq!(clicks(&game.sent()), 0, "never a click for a hotbar totem");
}

/// A totem in the main inventory needs a click: only when the bot may
/// click (it stands idle), and the inventory is closed again after it.
#[test]
fn a_stored_totem_is_clicked_in_only_when_idle_and_the_inventory_closed() {
    let mut game = game();
    game.sim.with_component_mut::<Inventory>(|inv| {
        *inv.inventory_menu.slot_mut(12).unwrap() = totem();
    });
    let mut state = idle::Totem::default();
    game.bot(|bot| idle::equip_totem(bot, &mut state, 0, false));
    game.ticks(1);
    let sent = game.sent();
    let hands = |p: &ServerboundGamePacket| {
        matches!(
            p,
            ServerboundGamePacket::ContainerClick(_)
                | ServerboundGamePacket::ContainerClose(_)
                | ServerboundGamePacket::SetCarriedItem(_)
                | ServerboundGamePacket::PlayerAction(_)
        )
    };
    assert!(!sent.iter().any(hands), "on the move: nothing, {sent:?}");
    game.bot(|bot| idle::equip_totem(bot, &mut state, 10, true));
    game.ticks(1);
    let sent = game.sent();
    let click = position(&sent, |p| match p {
        ServerboundGamePacket::ContainerClick(p) => Some((p.container_id, p.slot_num)),
        _ => None,
    });
    let (clicked_at, click) = click.expect("the click went out");
    assert_eq!(click, (0, 12));
    let close = position(&sent, |p| match p {
        ServerboundGamePacket::ContainerClose(p) => Some(p.container_id),
        _ => None,
    });
    let (closed_at, closed) = close.expect("the inventory was closed");
    assert_eq!(closed, 0);
    assert!(closed_at > clicked_at, "{sent:?}");
}

/// Nobody may be hit.
fn none() -> impl Fn(Uuid, &str) -> bool {
    |_, _| false
}

/// A player the tab list knows (the bot reads names from there), as the
/// server sends one before the player comes into view.
fn add_player(game: &mut Game, id: i32, uuid: Uuid, name: &str, at: Vec3) {
    use azalea::protocol::packets::game::{
        ClientboundPlayerInfoUpdate,
        c_player_info_update::{ActionEnumSet, PlayerInfoEntry},
    };
    game.sim.receive_packet(ClientboundPlayerInfoUpdate {
        actions: ActionEnumSet {
            add_player: true,
            initialize_chat: false,
            update_game_mode: false,
            update_listed: true,
            update_latency: false,
            update_display_name: false,
            update_list_order: false,
            update_hat: false,
        },
        entries: vec![PlayerInfoEntry {
            profile: azalea::auth::game_profile::GameProfile::new(uuid, name.to_owned()),
            listed: true,
            ..Default::default()
        }],
    });
    let mut packet = make_basic_add_entity(EntityKind::Player, id, at);
    packet.uuid = uuid;
    game.sim.receive_packet(packet);
}

/// Run auto-kill for ticks 100 to 119 (a scan every fourth) and say which
/// entities were hit.
fn fight(game: &mut Game, kill: &idle::AutoKill, players: idle::MayHit) -> Vec<i32> {
    let mut attack = idle::Attack::default();
    for tick in 100..120 {
        let scan = tick % 4 == 0;
        game.bot(|bot| {
            idle::attack_nearest(bot, kill, &mut attack, (tick, scan, false), None, players)
        });
        game.ticks(1);
    }
    let mut hit = attacks(&game.sent());
    hit.dedup();
    hit
}

fn kill_with(json: &str) -> idle::AutoKill {
    let mut kill: idle::AutoKill = serde_json::from_str(json).unwrap();
    kill.check().unwrap();
    kill
}

/// A zombie standing two blocks east of the player, and auto-kill for it.
fn zombie_east(game: &mut Game, x: f64) -> idle::AutoKill {
    let zombie = make_basic_add_entity(EntityKind::Zombie, 7, Vec3::new(x, 64., 0.5));
    game.sim.receive_packet(zombie);
    // its box, and the attack cooldown of the join
    game.ticks(12);
    game.sent();
    let mut kill: idle::AutoKill =
        serde_json::from_str(r#"{"enabled": true, "range": 6.0}"#).unwrap();
    kill.check().unwrap();
    kill
}

fn attacks(sent: &[ServerboundGamePacket]) -> Vec<i32> {
    let attack = |p: &ServerboundGamePacket| match p {
        ServerboundGamePacket::Interact(p) if p.action == ActionType::Attack => Some(p.entity_id.0),
        _ => None,
    };
    sent.iter().filter_map(attack).collect()
}

/// Auto-kill fights like a player: it turns to the mob in one tick and
/// hits it two ticks later, when the server has the look. A hit in the
/// tick of the turn is one no player can make.
#[test]
fn a_mob_is_looked_at_first_and_hit_later() {
    let mut game = game();
    // looking south: the zombie is to the left
    game.pose(LookDirection::new(0., 0.));
    let kill = zombie_east(&mut game, 2.5);
    let mut attack = idle::Attack::default();
    let step = |game: &mut Game, attack: &mut idle::Attack, tick, scan| {
        let fighting = game.bot(|bot| {
            idle::attack_nearest(bot, &kill, attack, (tick, scan, false), None, &none())
        });
        game.ticks(1);
        (fighting, game.sent())
    };
    // not a scanning tick, nothing aimed at: nothing
    let (fighting, sent) = step(&mut game, &mut attack, 99, false);
    assert!(!fighting && attacks(&sent).is_empty());
    // the scan finds it: a look, no hit
    let (fighting, sent) = step(&mut game, &mut attack, 100, true);
    assert!(fighting && attack.aiming());
    let looked = position(&sent, |p| match p {
        ServerboundGamePacket::MovePlayerRot(p) => Some(p.look_direction),
        ServerboundGamePacket::MovePlayerPosRot(p) => Some(p.look_direction),
        _ => None,
    });
    let (_, look) = looked.expect("the look went to the server");
    assert!((look.y_rot() + 90.).abs() < 1., "east: {look:?}");
    assert!(look.x_rot() > 5., "down at its middle, not over its head");
    assert!(attacks(&sent).is_empty(), "no hit in the tick of the look");
    // the tick after: still waiting
    let (fighting, sent) = step(&mut game, &mut attack, 101, false);
    assert!(fighting && attacks(&sent).is_empty());
    // then the hit, with its swing
    let (fighting, sent) = step(&mut game, &mut attack, 100 + act::AIM_TICKS as u64, false);
    assert!(fighting && !attack.aiming());
    assert_eq!(attacks(&sent), [7], "{sent:?}");
    let swing = |p: &ServerboundGamePacket| matches!(p, ServerboundGamePacket::Swing(_));
    assert!(sent.iter().any(swing));
}

/// A mob past vanilla's reach is left alone, whatever `range` says, and
/// one behind a wall is not hit through it.
#[test]
fn no_hit_past_three_blocks_or_through_a_wall() {
    let mut game = game();
    // its box starts 3.7 blocks from the eyes; `range` is 6
    let kill = zombie_east(&mut game, 4.5);
    let mut attack = idle::Attack::default();
    assert!(!game.bot(|bot| idle::attack_nearest(
        bot,
        &kill,
        &mut attack,
        (100, true, false),
        None,
        &none()
    )));
    assert!(!attack.aiming());
    // in reach, but behind a two-block wall
    let mut game = self::game();
    let kill = zombie_east(&mut game, 2.5);
    game.set_block(BlockPos::new(1, 64, 0), BlockKind::Stone.into());
    game.set_block(BlockPos::new(1, 65, 0), BlockKind::Stone.into());
    game.ticks(1);
    game.sent();
    let mut attack = idle::Attack::default();
    let mut fighting = Vec::new();
    for tick in 100..120 {
        let scan = tick % 4 == 0;
        fighting.push(game.bot(|bot| {
            idle::attack_nearest(bot, &kill, &mut attack, (tick, scan, false), None, &none())
        }));
        game.ticks(1);
    }
    assert!(attacks(&game.sent()).is_empty());
    // fully walled-off mob is skipped upfront without turning toward the wall
    assert_eq!(fighting.iter().filter(|f| **f).count(), 0);
    assert!(!attack.aiming());

    // a nearer mob blocked behind a wall does not starve another clear mob in reach
    let mut game = self::game();
    let kill = zombie_east(&mut game, 2.0);
    let second = make_basic_add_entity(EntityKind::Zombie, 8, Vec3::new(0.5, 64., 3.0));
    game.sim.receive_packet(second);
    game.set_block(BlockPos::new(1, 64, 0), BlockKind::Stone.into());
    game.set_block(BlockPos::new(1, 65, 0), BlockKind::Stone.into());
    game.ticks(12);
    game.sent();
    let mut attack = idle::Attack::default();
    for tick in 100..120 {
        let scan = tick % 4 == 0;
        game.bot(|bot| {
            idle::attack_nearest(bot, &kill, &mut attack, (tick, scan, false), None, &none())
        });
        game.ticks(1);
    }
    assert!(
        attacks(&game.sent()).contains(&8),
        "expected unblocked mob 8 to be attacked: {:?}",
        game.sent()
    );
}

/// The packet tap in a running game: the server's packets come out of it
/// as they arrive, the ones nobody reads don't.
#[test]
fn the_tap_hands_on_the_games_packets() {
    let mut sim = Simulation::new(ConnectionProtocol::Game);
    let server = Arc::new(Mutex::new(ServerView::default()));
    let (tap, mut packets) = packets::PacketTap::new(server.lock().watching_flag(), false);
    sim.app.add_plugins(tap);
    sim.receive_packet(default_login_packet());
    sim.receive_packet(make_basic_empty_chunk(ChunkPos::new(0, 0), (384 + 64) / 16));
    sim.tick();
    sim.receive_packet(ClientboundSetTime {
        game_time: 123,
        day_time: 0,
        tick_day_time: true,
    });
    sim.receive_packet(ClientboundBlockUpdate {
        pos: FRONT,
        block_state: BlockKind::Stone.into(),
    });
    sim.tick();
    let mut got = Vec::new();
    while let Ok(packet) = packets.try_recv() {
        got.push(packet);
    }
    use azalea::protocol::packets::game::ClientboundGamePacket as P;
    assert!(
        matches!(got.as_slice(), [a, b]
        if matches!(**a, P::Login(_)) && matches!(&**b, P::SetTime(t) if t.game_time == 123)),
        "the login and the time, not the chunk or the block: {got:?}"
    );
}

/// With `raycast` off the hit goes through a wall; on, it never does.
#[test]
fn raycast_off_hits_through_a_wall() {
    for (raycast, hit) in [(true, false), (false, true)] {
        let mut game = game();
        zombie_east(&mut game, 2.5);
        game.set_block(BlockPos::new(1, 64, 0), BlockKind::Stone.into());
        game.set_block(BlockPos::new(1, 65, 0), BlockKind::Stone.into());
        game.ticks(1);
        game.sent();
        let kill = kill_with(&format!(
            r#"{{"enabled": true, "range": 6.0, "raycast": {raycast}}}"#
        ));
        assert_eq!(
            !fight(&mut game, &kill, &none()).is_empty(),
            hit,
            "{raycast}"
        );
    }
}

/// Players are hit only with `target_players`, and only the ones the bot
/// may hit: one it protects never is, even when aimed at already.
#[test]
fn players_are_hit_only_when_asked_and_never_the_protected() {
    let on = r#"{"enabled": true, "range": 6.0, "target_players": true}"#;
    let stranger = Uuid::from_u128(1234);
    let target = |may: idle::MayHit, json: &str| {
        let mut game = game();
        add_player(&mut game, 9, stranger, "Stranger", Vec3::new(2.5, 64., 0.5));
        game.ticks(12);
        game.sent();
        fight(&mut game, &kill_with(json), may)
    };
    assert_eq!(target(&|_, _| true, on), [9], "a stranger is hit");
    assert!(target(&none(), on).is_empty(), "a protected one is not");
    let by_name = |_: Uuid, name: &str| name != "Stranger";
    assert!(
        target(&by_name, on).is_empty(),
        "the name is what is checked"
    );
    let off = r#"{"enabled": true, "range": 6.0}"#;
    assert!(
        target(&|_, _| true, off).is_empty(),
        "players are off by default"
    );
}

/// A player aimed at who becomes protected before the hit is let go.
#[test]
fn a_target_that_becomes_protected_is_dropped() {
    let on = r#"{"enabled": true, "range": 6.0, "target_players": true}"#;
    let mut game = game();
    add_player(
        &mut game,
        9,
        Uuid::from_u128(1234),
        "Stranger",
        Vec3::new(2.5, 64., 0.5),
    );
    game.ticks(12);
    game.sent();
    let kill = kill_with(on);
    let mut attack = idle::Attack::default();
    let open = |_: Uuid, _: &str| true;
    // the scan aims at the stranger
    assert!(game.bot(|bot| {
        idle::attack_nearest(bot, &kill, &mut attack, (100, true, false), None, &open)
    }));
    assert!(attack.aiming());
    // now a friend: no hit, and the aim is gone
    for tick in 101..110 {
        game.ticks(1);
        game.bot(|bot| {
            idle::attack_nearest(bot, &kill, &mut attack, (tick, false, false), None, &none())
        });
    }
    assert!(!attack.aiming());
    assert!(attacks(&game.sent()).is_empty());
}

/// Neutral mobs only with `target_neutral`, and by default only angry ones.
#[test]
fn neutral_mobs_need_the_switch() {
    let hit = |json: &str| {
        let mut game = game();
        let mob = make_basic_add_entity(EntityKind::Enderman, 11, Vec3::new(2.5, 64., 0.5));
        game.sim.receive_packet(mob);
        game.ticks(12);
        game.sent();
        fight(&mut game, &kill_with(json), &none())
    };
    assert!(hit(r#"{"enabled": true, "range": 6.0}"#).is_empty());
    let neutral = r#"{"enabled": true, "range": 6.0, "target_neutral": true}"#;
    assert!(hit(neutral).is_empty(), "calm: left alone");
    let all =
        r#"{"enabled": true, "range": 6.0, "target_neutral": true, "only_aggressive": false}"#;
    assert_eq!(hit(all), [11]);
}

/// `attack_delay_ticks` holds the next hit back on top of the cooldown.
#[test]
fn an_attack_delay_waits_after_a_hit() {
    let hits = |delay: u32| {
        let mut game = game();
        zombie_east(&mut game, 2.5);
        let kill = kill_with(&format!(
            r#"{{"enabled": true, "range": 6.0, "attack_delay_ticks": {delay}}}"#
        ));
        let mut attack = idle::Attack::default();
        // far longer than a cooldown, but under it plus the delay
        for tick in 100..170 {
            let scan = tick % 4 == 0;
            game.bot(|bot| {
                idle::attack_nearest(bot, &kill, &mut attack, (tick, scan, false), None, &none())
            });
            game.ticks(1);
        }
        attacks(&game.sent()).len()
    };
    // the clock is real time in `charged`, so a long delay stops the second hit
    assert!(hits(0) >= 1);
    assert_eq!(hits(200), 1, "one hit, then the delay holds");
}

/// Two closer mobs behind a wall must not ping-pong forever and starve a clear mob.
#[test]
fn two_walled_mobs_do_not_starve_a_clear_mob() {
    let mut game = game();
    let kill = zombie_east(&mut game, 2.0);
    let wall_b = make_basic_add_entity(EntityKind::Zombie, 8, Vec3::new(0.5, 64., 2.2));
    let clear = make_basic_add_entity(EntityKind::Zombie, 9, Vec3::new(0.5, 64., -2.5));
    game.sim.receive_packet(wall_b);
    game.sim.receive_packet(clear);
    game.set_block(BlockPos::new(1, 64, 0), BlockKind::Stone.into());
    game.set_block(BlockPos::new(1, 65, 0), BlockKind::Stone.into());
    game.set_block(BlockPos::new(0, 64, 1), BlockKind::Stone.into());
    game.set_block(BlockPos::new(0, 65, 1), BlockKind::Stone.into());
    game.ticks(12);
    game.sent();
    let mut attack = idle::Attack::default();
    for tick in 100..160 {
        let scan = tick % 4 == 0;
        game.bot(|bot| {
            idle::attack_nearest(bot, &kill, &mut attack, (tick, scan, false), None, &none())
        });
        game.ticks(1);
    }
    assert!(attacks(&game.sent()).contains(&9));
}

/// Once the server puts a totem into offhand, `settle_until` unlocks so a
/// consecutive pop re-equips immediately instead of waiting 40 ticks.
#[test]
fn offhand_totem_confirmation_clears_settle_lockout() {
    let mut game = game();
    game.sim.with_component_mut::<Inventory>(|inv| {
        *inv.inventory_menu.slot_mut(36).unwrap() = totem();
        *inv.inventory_menu.slot_mut(45).unwrap() = totem();
    });
    let mut state = idle::Totem::default();
    state.settle_until = 40;
    game.bot(|bot| idle::equip_totem(bot, &mut state, 2, false));
    assert_eq!(state.settle_until, 0);
}

/// Pigman farm killing window: bottom slab at y=65 (covers 65.0..65.5) and
/// solid block at y=66 (covers 66.0..67.0). Eye is at 65.62, so the center
/// ray hits the bottom slab while the head ray passes through the 65.5..66.0
/// gap and hits with `raycast: true`.
#[test]
fn bottom_slab_pigman_farm_hits_through_gap_with_raycast_on() {
    let mut game = game();
    let pigman = make_basic_add_entity(EntityKind::ZombifiedPiglin, 12, Vec3::new(2.5, 64., 0.5));
    game.sim.receive_packet(pigman);
    game.set_block(BlockPos::new(1, 65, 0), BlockKind::StoneSlab.into());
    game.set_block(BlockPos::new(1, 66, 0), BlockKind::Stone.into());
    game.ticks(12);
    game.sent();
    let kill = kill_with(
        r#"{"enabled": true, "range": 6.0, "mobs": ["zombified_piglin"], "raycast": true}"#,
    );
    assert_eq!(fight(&mut game, &kill, &none()), [12]);
}

/// With `raycast: false`, a pigman jostled sideways during `AIM_TICKS` still
/// gets hit on tick 102 instead of endlessly re-aiming.
#[test]
fn crowded_jostling_pigmen_still_get_hit_with_raycast_off() {
    let mut game = game();
    let pigman = make_basic_add_entity(EntityKind::ZombifiedPiglin, 13, Vec3::new(2.5, 64., 0.5));
    game.sim.receive_packet(pigman);
    game.ticks(12);
    game.sent();
    let kill = kill_with(
        r#"{"enabled": true, "range": 6.0, "mobs": ["zombified_piglin"], "raycast": false}"#,
    );
    let mut attack = idle::Attack::default();
    // tick 100: scan and aim at initial position
    assert!(game.bot(|bot| {
        idle::attack_nearest(bot, &kill, &mut attack, (100, true, false), None, &none())
    }));
    game.ticks(1);
    // tick 101: pigman gets jostled sideways out of the original crosshair ray
    let target = game
        .bot(|bot| bot.entity_by_minecraft_id(azalea::core::entity_id::MinecraftEntityId(13)))
        .unwrap()
        .unwrap()
        .id();
    *game
        .sim
        .app
        .world_mut()
        .get_mut::<Position>(target)
        .unwrap() = Position::new(Vec3::new(2.5, 64., 1.8));
    game.bot(|bot| {
        idle::attack_nearest(bot, &kill, &mut attack, (101, false, false), None, &none())
    });
    game.ticks(1);
    // tick 102: attack still fires immediately
    game.bot(|bot| {
        idle::attack_nearest(bot, &kill, &mut attack, (102, false, false), None, &none())
    });
    game.ticks(1);
    assert_eq!(attacks(&game.sent()), [13]);
}
