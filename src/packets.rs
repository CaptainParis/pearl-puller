//! The bot's own ECS plugins: the few packets its code reads, taken where
//! they arrive, and the crosshair computed once per tick.
//!
//! `Event::Packet` (azalea's `packet-event` feature) hands every packet
//! from the server to the handler: an event and a task for each, thousands
//! a second near a farm, to find the handful that matter here. [`PacketTap`]
//! reads them in the ECS instead and passes on only those.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

// `#[derive(Resource)]` writes its paths as `bevy_ecs::…`
use azalea::ecs as bevy_ecs;
use azalea::protocol::packets::game::c_game_event::EventType;
use azalea::{
    app::{App, Plugin, Update},
    core::tick::GameTick,
    ecs::prelude::*,
    interact::{
        handle_start_use_item_queued,
        pick::{HitResultOnInputs, update_hit_result_component_on_inputs},
    },
    mining::MiningSystems,
    packet::game::ReceiveGamePacketEvent,
    protocol::packets::game::ClientboundGamePacket,
    registry::builtin::EntityKind,
};
use tokio::sync::mpsc;

/// Atomic gate combining `live` (bit 0) and `pending_adds` (upper 63 bits) in
/// one `AtomicU64` so `has_any()` is a single race-free `Acquire` load.
#[derive(Clone, Default)]
struct LiveGate(Arc<AtomicU64>);

impl LiveGate {
    fn has_any(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    fn set_live(&self, live: bool) {
        let _ = self.0.try_update(Ordering::Release, Ordering::Relaxed, |v| {
            Some((v & !1) | u64::from(live))
        });
    }

    fn begin_add(&self) {
        self.0.fetch_add(2, Ordering::Release);
    }

    fn finish_add(&self, live: bool) {
        let _ = self.0.try_update(Ordering::Release, Ordering::Relaxed, |v| {
            Some((v.saturating_sub(2) & !1) | u64::from(live))
        });
    }

    fn drop_add(&self) {
        let _ = self.0.try_update(Ordering::Release, Ordering::Relaxed, |v| {
            Some(v.saturating_sub(2))
        });
    }
}

/// Race-free atomic gate for whether the bot is tracking live pearls or has
/// forwarded `AddEntity(EnderPearl)` packets not yet processed on the task side.
#[derive(Clone, Default)]
pub struct PearlFilter(LiveGate);

impl PearlFilter {
    /// Whether any tracked pearl is live or an add packet is still in flight.
    pub fn has_any(&self) -> bool {
        self.0.has_any()
    }

    pub(crate) fn begin_add(&self) {
        self.0.begin_add();
    }

    /// Record whether `tracker` currently holds any live pearls.
    pub fn set_live(&self, live: bool) {
        self.0.set_live(live);
    }

    /// Update `live` after processing a forwarded `AddEntity(EnderPearl)` and
    /// release its in-flight token so `RemoveEntities` cannot fall through a gap.
    pub fn finish_add(&self, live: bool) {
        self.0.finish_add(live);
    }

    /// A forwarded add was dropped before it was handled.
    pub(crate) fn drop_add(&self) {
        self.0.drop_add();
    }
}

/// The visual range gate: whether alerts are on, and whether any player
/// is tracked or an add is in flight (only then do removals matter).
#[derive(Clone, Default)]
pub struct PlayerFilter {
    enabled: Arc<AtomicBool>,
    gate: LiveGate,
}

impl PlayerFilter {
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    /// Whether a tracked player or an in-flight add may be removed.
    pub fn has_any(&self) -> bool {
        self.gate.has_any()
    }

    pub fn set_live(&self, live: bool) {
        self.gate.set_live(live);
    }

    pub(crate) fn begin_add(&self) {
        self.gate.begin_add();
    }

    /// After a forwarded player add was handled.
    pub fn finish_add(&self, live: bool) {
        self.gate.finish_add(live);
    }

    /// A forwarded add was dropped before it was handled.
    pub(crate) fn drop_add(&self) {
        self.gate.drop_add();
    }
}

/// When a packet from the server last came, for the watchdog: a connection
/// that goes quiet without closing (black-holed) is never noticed otherwise.
/// Milliseconds since the clock was made.
#[derive(Clone)]
pub struct PacketClock {
    base: std::time::Instant,
    last: Arc<AtomicU64>,
}

impl Default for PacketClock {
    fn default() -> Self {
        Self {
            base: std::time::Instant::now(),
            last: Arc::default(),
        }
    }
}

impl PacketClock {
    fn ms(&self, at: std::time::Instant) -> u64 {
        at.saturating_duration_since(self.base).as_millis() as u64
    }

    /// A packet came (or a login: the count starts there).
    pub fn touch_at(&self, at: std::time::Instant) {
        self.last.store(self.ms(at), Ordering::Relaxed);
    }

    pub fn touch(&self) {
        self.touch_at(std::time::Instant::now());
    }

    /// How long since the last [`Self::touch_at`].
    pub fn idle_at(&self, now: std::time::Instant) -> std::time::Duration {
        let last = self.last.load(Ordering::Relaxed);
        std::time::Duration::from_millis(self.ms(now).saturating_sub(last))
    }
}

/// No packet for this long while in the game (the server's keepalives come
/// about every 15 s) is a dead connection.
pub const PACKET_SILENCE: std::time::Duration = std::time::Duration::from_secs(45);

/// Most packets waiting for the task that handles them. Past it the newest
/// are dropped (and counted): the task is stuck, and memory must not grow
/// with it.
pub const TAP_CAP: usize = 16_384;

/// Whether the autolog or the totem alerts want totem pops (thunder changes are rare: always
/// read, so the state is known when the autolog is switched on).
#[derive(Clone, Default)]
pub struct EventFilter {
    pops: Arc<AtomicBool>,
}

impl EventFilter {
    pub fn set(&self, pops: bool) {
        self.pops.store(pops, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn get(&self) -> bool {
        self.pops.load(Ordering::Relaxed)
    }
}

/// Whether the server's queue texts are read (the tab list header and the
/// action bar): set by the config, so a switch applies at once.
/// Bit 0 = enabled, bit 1 = quiet. `world_gen` prevents a stale `watch_tick`
/// from re-quieting a new world before `on_packet` handles `Login`/`Respawn`.
#[derive(Clone, Default)]
pub struct TextFilter {
    flags: Arc<AtomicU8>,
    world_gen: Arc<AtomicU64>,
}

impl TextFilter {
    const ENABLED: u8 = 1;
    const QUIET: u8 = 2;

    pub fn set(&self, on: bool) {
        if on {
            self.flags.fetch_or(Self::ENABLED, Ordering::Relaxed);
        } else {
            self.flags.fetch_and(!Self::ENABLED, Ordering::Relaxed);
        }
    }

    /// Hold the texts back though they are wanted: the bot is in the game
    /// for good and nothing reads a queue any more (see [`texts_quiet`]).
    pub fn set_quiet(&self, quiet: bool) {
        if quiet {
            self.flags.fetch_or(Self::QUIET, Ordering::Release);
        } else {
            self.flags.fetch_and(!Self::QUIET, Ordering::Release);
        }
    }

    /// Only apply `quiet` if no `Login`/`Respawn` bumped `world_gen` since `gen`.
    pub fn set_quiet_if(&self, quiet: bool, expected_gen: u64) {
        if !quiet || self.world_gen() == expected_gen {
            self.set_quiet(quiet);
            if quiet && self.world_gen() != expected_gen {
                self.set_quiet(false);
            }
        }
    }

    pub fn world_gen(&self) -> u64 {
        self.world_gen.load(Ordering::Acquire)
    }

    fn bump_world(&self) {
        self.world_gen.fetch_add(1, Ordering::Release);
        self.set_quiet(false);
    }

    pub fn get(&self) -> bool {
        let f = self.flags.load(Ordering::Acquire);
        (f & Self::ENABLED) != 0 && (f & Self::QUIET) == 0
    }
}

/// How long the bot is in the game before its queue texts stop.
pub const TEXTS_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether the queue texts are held back: the bot has been in the game
/// (online, in no queue) since `in_game_since` for [`TEXTS_GRACE`], and
/// nothing configured (`needed_in_game`) reads the queue in the game.
///
/// Never on a server that has queued the bot (`queued_before`): there a
/// queue may come back without a new login (its texts going stale looks like
/// the game), and dropped texts would never end it.
pub fn texts_quiet(
    in_game_since: Option<std::time::Instant>,
    now: std::time::Instant,
    needed_in_game: bool,
    queued_before: bool,
) -> bool {
    !needed_in_game
        && !queued_before
        && in_game_since.is_some_and(|t| now.saturating_duration_since(t) >= TEXTS_GRACE)
}

/// What the tap passes on beyond the always-read packets.
#[derive(Clone, Copy, Default)]
pub struct Want {
    /// A pull is confirming (only then do block changes matter).
    pub watching: bool,
    /// A pearl is tracked or an add is in flight.
    pub pearls: bool,
    /// Someone shows the server's queue (tab list header, action bar).
    pub texts: bool,
    /// Visual range alerts are on: player spawns matter.
    pub players: bool,
    /// A player is tracked or an add is in flight: removals matter.
    pub players_live: bool,
    /// Totem pops matter (auto disconnect).
    pub pops: bool,
}

/// Whether the bot's code reads `packet`, given what `want` says is wanted
/// (see [`Want`]). The queue's texts are read from the tab list header and
/// the action bar.
pub fn relevant(packet: &ClientboundGamePacket, want: Want) -> bool {
    match packet {
        ClientboundGamePacket::Login(_)
        | ClientboundGamePacket::Respawn(_)
        | ClientboundGamePacket::SetTime(_)
        | ClientboundGamePacket::BlockChangedAck(_)
        | ClientboundGamePacket::SetHealth(_) => true,
        ClientboundGamePacket::RemoveEntities(_) => {
            want.watching || want.pearls || want.players_live
        }
        ClientboundGamePacket::BlockUpdate(_) | ClientboundGamePacket::SectionBlocksUpdate(_) => {
            want.watching
        }
        ClientboundGamePacket::TabList(_) | ClientboundGamePacket::SetActionBarText(_) => {
            want.texts
        }
        ClientboundGamePacket::GameEvent(p) => matches!(
            p.event,
            EventType::ThunderLevelChange | EventType::StopRaining
        ),
        ClientboundGamePacket::EntityEvent(p) => {
            want.pops && p.event_id == crate::autolog::TOTEM_EVENT
        }
        ClientboundGamePacket::AddEntity(p) => match p.entity_type {
            EntityKind::EnderPearl => true,
            EntityKind::Player => want.players,
            _ => false,
        },
        _ => false,
    }
}

/// Passes the packets that are [`relevant`] on to one receiver, in the
/// order they came. This app runs one bot, so every packet is its own.
///
/// The system only filters and sends using lock-free atomics, never taking
/// any bot or pull mutex on the ECS thread.
#[derive(Clone, Resource)]
pub struct PacketTap {
    tx: mpsc::Sender<Arc<ClientboundGamePacket>>,
    dropped: Arc<AtomicU64>,
    clock: PacketClock,
    watching: Arc<AtomicBool>,
    pearls: PearlFilter,
    players: PlayerFilter,
    events: EventFilter,
    texts: TextFilter,
}

impl PacketTap {
    /// The plugin, and where its packets come out.
    pub fn new(
        watching: Arc<AtomicBool>,
        texts: bool,
    ) -> (Self, mpsc::Receiver<Arc<ClientboundGamePacket>>) {
        Self::with_cap(watching, texts, TAP_CAP)
    }

    fn with_cap(
        watching: Arc<AtomicBool>,
        texts: bool,
        cap: usize,
    ) -> (Self, mpsc::Receiver<Arc<ClientboundGamePacket>>) {
        let (tx, rx) = mpsc::channel(cap);
        (
            Self {
                tx,
                dropped: Arc::default(),
                clock: PacketClock::default(),
                watching,
                pearls: PearlFilter::default(),
                players: PlayerFilter::default(),
                events: EventFilter::default(),
                texts: {
                    let gate = TextFilter::default();
                    gate.set(texts);
                    gate
                },
            },
            rx,
        )
    }

    /// When a packet last came.
    pub fn clock(&self) -> PacketClock {
        self.clock.clone()
    }

    /// Pass `packet` on; false if the queue was full and it was dropped.
    fn forward(&self, packet: Arc<ClientboundGamePacket>) -> bool {
        if self.tx.try_send(packet).is_ok() {
            return true;
        }
        let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 || n.is_multiple_of(1000) {
            eprintln!("packet queue full: {n} packets dropped");
        }
        false
    }

    /// Atomic filter handle updated by the packet consumer task.
    pub fn pearls(&self) -> PearlFilter {
        self.pearls.clone()
    }

    /// The visual range gate, set by the config.
    pub fn players(&self) -> PlayerFilter {
        self.players.clone()
    }

    /// The queue texts gate, set by the config.
    pub fn texts(&self) -> TextFilter {
        self.texts.clone()
    }

    /// The totem pop gate, set by the config.
    pub fn events(&self) -> EventFilter {
        self.events.clone()
    }
}

impl Plugin for PacketTap {
    fn build(&self, app: &mut App) {
        // adding a message twice is harmless: whichever plugin builds
        // first adds it
        app.add_message::<ReceiveGamePacketEvent>()
            .add_message::<azalea::packet::login::ReceiveLoginPacketEvent>()
            .add_message::<azalea::packet::config::ReceiveConfigPacketEvent>()
            .insert_resource(self.clone())
            .add_systems(Update, (touch_handshake_packets, forward_packets));
    }
}

fn touch_handshake_packets(
    tap: Res<PacketTap>,
    mut login: MessageReader<azalea::packet::login::ReceiveLoginPacketEvent>,
    mut config: MessageReader<azalea::packet::config::ReceiveConfigPacketEvent>,
) {
    if login.read().count() > 0 || config.read().count() > 0 {
        tap.clock.touch();
    }
}

fn forward_packets(tap: Res<PacketTap>, mut packets: MessageReader<ReceiveGamePacketEvent>) {
    if packets.is_empty() {
        return;
    }
    tap.clock.touch();
    let watching = tap.watching.load(Ordering::Acquire);
    let mut want = Want {
        watching,
        pearls: tap.pearls.has_any(),
        texts: tap.texts.get(),
        players: tap.players.enabled(),
        players_live: tap.players.has_any(),
        pops: tap.events.pops.load(Ordering::Relaxed),
    };
    for event in packets.read() {
        // a new world may be a queue lobby: its first texts are wanted, so
        // the gate opens here and not when the packet is handled later
        if matches!(
            &*event.packet,
            ClientboundGamePacket::Login(_) | ClientboundGamePacket::Respawn(_)
        ) {
            tap.texts.bump_world();
            want.texts = tap.texts.get();
        }
        if relevant(&event.packet, want) {
            let added = match &*event.packet {
                ClientboundGamePacket::AddEntity(p) if p.entity_type == EntityKind::EnderPearl => {
                    tap.pearls.begin_add();
                    want.pearls = true;
                    Some(EntityKind::EnderPearl)
                }
                ClientboundGamePacket::AddEntity(p) if p.entity_type == EntityKind::Player => {
                    tap.players.begin_add();
                    want.players_live = true;
                    Some(EntityKind::Player)
                }
                _ => None,
            };
            // the receiver is gone only when the program ends
            if !tap.forward(event.packet.clone()) {
                match added {
                    Some(EntityKind::EnderPearl) => tap.pearls.drop_add(),
                    Some(EntityKind::Player) => tap.players.drop_add(),
                    _ => {}
                }
            }
        }
    }
}

/// Computes what the bot looks at once per game tick, when its look or the
/// world around it changed, instead of on every frame (azalea's default: a
/// raycast per frame, for a bot that clicks something a few times a day).
/// It runs before a queued click is sent, as a vanilla client picks at the
/// start of its tick.
pub struct PickOnTicks;

impl Plugin for PickOnTicks {
    fn build(&self, app: &mut App) {
        app.init_resource::<HitResultOnInputs>().add_systems(
            GameTick,
            update_hit_result_component_on_inputs
                .before(handle_start_use_item_queued)
                .before(MiningSystems),
        );
    }
}

#[cfg(test)]
mod tests {
    use azalea::{
        BlockPos, Vec3,
        block::BlockState,
        core::entity_id::MinecraftEntityId,
        protocol::packets::{
            Packet,
            game::{
                ClientboundAddEntity, ClientboundBlockUpdate, ClientboundEntityEvent,
                ClientboundGameEvent, ClientboundKeepAlive, ClientboundRemoveEntities,
                ClientboundSetActionBarText, ClientboundSetTime,
            },
        },
    };
    use parking_lot::Mutex;

    use super::*;
    use crate::pull::{ServerView, Watch};

    fn time(game_time: u64) -> ClientboundGamePacket {
        ClientboundGamePacket::SetTime(ClientboundSetTime {
            game_time,
            day_time: 0,
            tick_day_time: true,
        })
    }

    fn block_update() -> ClientboundGamePacket {
        ClientboundGamePacket::BlockUpdate(ClientboundBlockUpdate {
            pos: BlockPos::new(1, 2, 3),
            block_state: BlockState::AIR,
        })
    }

    fn action_bar() -> ClientboundGamePacket {
        Packet::into_variant(ClientboundSetActionBarText {
            text: "Position in queue: 5".into(),
        })
    }

    fn respawn() -> ClientboundGamePacket {
        use azalea::{
            core::game_type::{GameMode, OptionalGameType},
            protocol::packets::{common::CommonPlayerSpawnInfo, game::ClientboundRespawn},
            registry::{DataRegistry, data::DimensionKind, identifier::Identifier},
        };
        ClientboundGamePacket::Respawn(Box::new(ClientboundRespawn {
            common: CommonPlayerSpawnInfo {
                dimension_type: DimensionKind::new_raw(0),
                dimension: Identifier::new("minecraft:overworld"),
                seed: 7,
                game_type: GameMode::Survival,
                previous_game_type: OptionalGameType(None),
                is_debug: false,
                is_flat: false,
                last_death_location: None,
                portal_cooldown: 0,
                sea_level: 63,
            },
            data_to_keep: 0,
        }))
    }

    fn keep_alive() -> ClientboundGamePacket {
        ClientboundGamePacket::KeepAlive(ClientboundKeepAlive { id: 1 })
    }

    fn remove() -> ClientboundGamePacket {
        ClientboundGamePacket::RemoveEntities(ClientboundRemoveEntities {
            entity_ids: vec![MinecraftEntityId(7)],
        })
    }

    fn game_event(event: EventType) -> ClientboundGamePacket {
        ClientboundGamePacket::GameEvent(ClientboundGameEvent { event, param: 1.0 })
    }

    #[test]
    fn health_and_rain_stop_always_pass() {
        use azalea::protocol::packets::game::ClientboundSetHealth;
        let health = ClientboundGamePacket::SetHealth(ClientboundSetHealth {
            health: 5.0,
            food: 20,
            saturation: 5.0,
        });
        assert!(relevant(&health, Want::default()));
        assert!(relevant(
            &game_event(EventType::StopRaining),
            Want::default()
        ));
        assert!(!relevant(&rain(), Want::default()));
    }

    fn thunder() -> ClientboundGamePacket {
        game_event(EventType::ThunderLevelChange)
    }

    fn rain() -> ClientboundGamePacket {
        game_event(EventType::RainLevelChange)
    }

    fn entity_event(event_id: u8) -> ClientboundGamePacket {
        ClientboundGamePacket::EntityEvent(ClientboundEntityEvent {
            entity_id: MinecraftEntityId(7),
            event_id,
        })
    }

    fn pop() -> ClientboundGamePacket {
        entity_event(crate::autolog::TOTEM_EVENT)
    }

    fn other_event() -> ClientboundGamePacket {
        entity_event(2)
    }

    fn add_pearl() -> ClientboundGamePacket {
        add_kind(EntityKind::EnderPearl)
    }

    fn add_player() -> ClientboundGamePacket {
        add_kind(EntityKind::Player)
    }

    fn add_kind(entity_type: EntityKind) -> ClientboundGamePacket {
        ClientboundGamePacket::AddEntity(ClientboundAddEntity {
            id: MinecraftEntityId(7),
            uuid: uuid::Uuid::from_u128(7),
            entity_type,
            position: Vec3::ZERO,
            x_rot: 0,
            y_rot: 0,
            y_head_rot: 0,
            data: 0,
            movement: Default::default(),
        })
    }

    #[test]
    fn only_the_packets_the_bot_reads_are_relevant() {
        for watching in [false, true] {
            for pearls in [false, true] {
                for texts in [false, true] {
                    for players in [false, true] {
                        let w = Want {
                            watching,
                            pearls,
                            texts,
                            players,
                            players_live: players,
                            pops: !players,
                        };
                        assert!(relevant(&time(1), w));
                        assert!(relevant(&add_pearl(), w));
                        assert_eq!(relevant(&add_player(), w), players);
                        assert_eq!(relevant(&remove(), w), watching || pearls || players);
                        assert!(!relevant(&keep_alive(), w));
                        assert_eq!(relevant(&block_update(), w), watching);
                        assert_eq!(relevant(&action_bar(), w), texts);
                        assert!(relevant(&thunder(), w));
                        assert!(!relevant(&rain(), w));
                        assert_eq!(relevant(&pop(), w), !players);
                        assert!(!relevant(&other_event(), w));
                    }
                }
            }
        }
    }

    /// The plugin in a real app: packets written as azalea writes them come
    /// out of the receiver, filtered, in order, each once.
    #[test]
    fn the_tap_forwards_relevant_packets_in_order() {
        let server = Arc::new(Mutex::new(ServerView::default()));
        let (tap, mut rx) = PacketTap::new(server.lock().watching_flag(), false);
        let pearls = tap.pearls();
        let tap_players = tap.players();
        let events = tap.events();
        let texts = tap.texts();
        let mut app = App::new();
        app.add_plugins(tap);
        let send = |app: &mut App, packets: Vec<ClientboundGamePacket>| {
            for packet in packets {
                app.world_mut().write_message(ReceiveGamePacketEvent {
                    entity: Entity::PLACEHOLDER,
                    packet: Arc::new(packet),
                });
            }
            app.update();
        };
        send(
            &mut app,
            vec![
                time(1),
                keep_alive(),
                block_update(),
                action_bar(),
                remove(),
                time(2),
            ],
        );
        let mut got = Vec::new();
        while let Ok(packet) = rx.try_recv() {
            got.push(packet);
        }
        assert_eq!(
            got.len(),
            2,
            "time, time (remove dropped without live pearls): {got:?}"
        );
        assert!(matches!(&*got[0], ClientboundGamePacket::SetTime(p) if p.game_time == 1));
        assert!(matches!(&*got[1], ClientboundGamePacket::SetTime(p) if p.game_time == 2));
        // a frame with no packets sends nothing again
        send(&mut app, vec![]);
        assert!(rx.try_recv().is_err());

        // AddEntity(EnderPearl) and RemoveEntities in the same frame both pass
        // before finish_add is even called, avoiding any race
        send(&mut app, vec![add_pearl(), remove()]);
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::AddEntity(_))
        ));
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::RemoveEntities(_))
        ));
        assert!(pearls.has_any());
        // still tracked after consumer marks live = true
        pearls.finish_add(true);
        assert!(pearls.has_any());
        send(&mut app, vec![remove()]);
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::RemoveEntities(_))
        ));
        // once live pearls clear, RemoveEntities is gated out again
        pearls.set_live(false);
        assert!(!pearls.has_any());
        send(&mut app, vec![remove()]);
        assert!(rx.try_recv().is_err());

        // player spawns pass only with alerts on, and then removals follow
        let players = tap_players;
        send(&mut app, vec![add_player(), remove()]);
        assert!(rx.try_recv().is_err());
        players.set_enabled(true);
        send(&mut app, vec![add_player(), remove()]);
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::AddEntity(_))
        ));
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::RemoveEntities(_))
        ));
        players.finish_add(false);
        send(&mut app, vec![remove()]);
        assert!(rx.try_recv().is_err());
        players.set_enabled(false);

        // the queue's texts pass once something reads them, live
        send(&mut app, vec![action_bar()]);
        assert!(rx.try_recv().is_err());
        texts.set(true);
        send(&mut app, vec![action_bar()]);
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::SetActionBarText(_))
        ));
        // in the game for good: held back, and back on at the next login
        texts.set_quiet(true);
        send(&mut app, vec![action_bar()]);
        assert!(rx.try_recv().is_err());
        texts.set_quiet(false);
        send(&mut app, vec![action_bar()]);
        assert!(rx.try_recv().is_ok());
        // a login or respawn opens the gate for the texts right behind it, in
        // the same frame
        texts.set_quiet(true);
        send(&mut app, vec![respawn(), action_bar()]);
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::Respawn(_))
        ));
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::SetActionBarText(_))
        ));
        assert!(texts.get());
        texts.set(false);

        // thunder always passes, pops only when the autolog wants them
        send(&mut app, vec![thunder(), pop(), rain()]);
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::GameEvent(_))
        ));
        assert!(rx.try_recv().is_err());
        events.set(true);
        send(&mut app, vec![thunder(), pop(), other_event()]);
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::GameEvent(_))
        ));
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::EntityEvent(p)) if p.event_id == 35
        ));
        assert!(rx.try_recv().is_err());
        events.set(false);

        // while a pull confirms, block changes and removals come through too
        server.lock().set_watch(Watch {
            trapdoor: BlockPos::new(1, 2, 3),
            pearl: MinecraftEntityId(7),
            state: None,
            pearl_removed: false,
        });
        send(&mut app, vec![block_update(), remove(), keep_alive()]);
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::BlockUpdate(_))
        ));
        assert!(matches!(
            rx.try_recv().as_deref(),
            Ok(ClientboundGamePacket::RemoveEntities(_))
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn texts_stop_after_the_grace_in_the_game_unless_needed() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let after = |s| t0 + Duration::from_secs(s);
        assert!(!texts_quiet(None, after(999), false, false), "not in game");
        assert!(!texts_quiet(Some(t0), after(29), false, false), "the grace");
        assert!(texts_quiet(Some(t0), after(30), false, false));
        assert!(
            !texts_quiet(Some(t0), after(999), true, false),
            "something reads it"
        );
        assert!(
            !texts_quiet(Some(t0), after(999), false, true),
            "the server queues"
        );
    }

    #[test]
    fn a_full_tap_drops_the_new_packets_and_counts_them() {
        let (tap, mut rx) = PacketTap::with_cap(Arc::new(AtomicBool::new(false)), false, 2);
        let packet = |n| Arc::new(time(n));
        assert!(tap.forward(packet(1)) && tap.forward(packet(2)));
        assert!(!tap.forward(packet(3)));
        assert_eq!(tap.dropped.load(Ordering::Relaxed), 1);
        let got: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(got.len(), 2, "the oldest were kept, in order");
        assert!(tap.forward(packet(4)), "room again");
    }

    #[test]
    fn the_packet_clock_counts_the_silence() {
        let clock = PacketClock::default();
        let t0 = std::time::Instant::now();
        clock.touch_at(t0);
        let later = t0 + PACKET_SILENCE + std::time::Duration::from_secs(1);
        assert!(clock.idle_at(later) >= PACKET_SILENCE);
        clock.touch_at(later);
        assert!(clock.idle_at(later) < std::time::Duration::from_secs(1));
        // a touch in the future of `now` is no silence at all
        assert_eq!(clock.idle_at(t0), std::time::Duration::ZERO);
    }

    #[test]
    fn live_gate_tracks_pending_adds_and_drops_atomically() {
        let pearls = PearlFilter::default();
        assert!(!pearls.has_any());
        pearls.begin_add();
        assert!(pearls.has_any());
        pearls.finish_add(true);
        assert!(pearls.has_any());
        pearls.set_live(false);
        assert!(!pearls.has_any());
        pearls.begin_add();
        pearls.drop_add();
        assert!(!pearls.has_any());
        // extra drop_add never underflows
        pearls.drop_add();
        assert!(!pearls.has_any());
    }

    #[test]
    fn text_filter_world_gen_guards_stale_quiet() {
        let texts = TextFilter::default();
        texts.set(true);
        let gen0 = texts.world_gen();
        texts.bump_world();
        assert!(texts.get());
        texts.set_quiet_if(true, gen0);
        assert!(texts.get(), "stale gen must not quiet new world");
        let gen1 = texts.world_gen();
        texts.set_quiet_if(true, gen1);
        assert!(!texts.get());
    }
}
