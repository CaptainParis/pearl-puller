//! The bot's own ECS plugins: the few packets its code reads, taken where
//! they arrive, and the crosshair computed once per tick.
//!
//! `Event::Packet` (azalea's `packet-event` feature) hands every packet
//! from the server to the handler: an event and a task for each, thousands
//! a second near a farm, to find the handful that matter here. [`PacketTap`]
//! reads them in the ECS instead and passes on only those.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

// `#[derive(Resource)]` writes its paths as `bevy_ecs::…`
use azalea::ecs as bevy_ecs;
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

/// Race-free atomic gate for whether the bot is tracking live pearls or has
/// forwarded `AddEntity(EnderPearl)` packets not yet processed on the task side.
#[derive(Clone, Default)]
pub struct PearlFilter {
    live: Arc<AtomicBool>,
    pending_adds: Arc<AtomicU64>,
}

impl PearlFilter {
    /// Whether any tracked pearl is live or an add packet is still in flight.
    pub fn has_any(&self) -> bool {
        self.live.load(Ordering::SeqCst) || self.pending_adds.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn begin_add(&self) {
        self.pending_adds.fetch_add(1, Ordering::SeqCst);
    }

    /// Record whether `tracker` currently holds any live pearls.
    pub fn set_live(&self, live: bool) {
        self.live.store(live, Ordering::SeqCst);
    }

    /// Update `live` after processing a forwarded `AddEntity(EnderPearl)` and
    /// release its in-flight token so `RemoveEntities` cannot fall through a gap.
    pub fn finish_add(&self, live: bool) {
        self.live.store(live, Ordering::SeqCst);
        self.pending_adds.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether the bot's code reads `packet`. `watching`: a pull is confirming
/// (only then do block changes matter). `pearls`: at least one pearl is tracked
/// or an add is in flight (only then do `RemoveEntities` matter outside confirmation).
/// `texts`: someone shows the server's queue (the attach listener's server list, or
/// the API's status), which is read from the tab list header and the action bar.
pub fn relevant(packet: &ClientboundGamePacket, watching: bool, pearls: bool, texts: bool) -> bool {
    match packet {
        ClientboundGamePacket::Login(_)
        | ClientboundGamePacket::Respawn(_)
        | ClientboundGamePacket::SetTime(_)
        | ClientboundGamePacket::BlockChangedAck(_) => true,
        ClientboundGamePacket::RemoveEntities(_) => watching || pearls,
        ClientboundGamePacket::BlockUpdate(_) | ClientboundGamePacket::SectionBlocksUpdate(_) => {
            watching
        }
        ClientboundGamePacket::TabList(_) | ClientboundGamePacket::SetActionBarText(_) => texts,
        ClientboundGamePacket::AddEntity(p) => p.entity_type == EntityKind::EnderPearl,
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
    tx: mpsc::UnboundedSender<Arc<ClientboundGamePacket>>,
    watching: Arc<AtomicBool>,
    pearls: PearlFilter,
    texts: bool,
}

impl PacketTap {
    /// The plugin, and where its packets come out.
    pub fn new(
        watching: Arc<AtomicBool>,
        texts: bool,
    ) -> (Self, mpsc::UnboundedReceiver<Arc<ClientboundGamePacket>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                watching,
                pearls: PearlFilter::default(),
                texts,
            },
            rx,
        )
    }

    /// Atomic filter handle updated by the packet consumer task.
    pub fn pearls(&self) -> PearlFilter {
        self.pearls.clone()
    }
}

impl Plugin for PacketTap {
    fn build(&self, app: &mut App) {
        // adding a message twice is harmless: whichever plugin builds
        // first adds it
        app.add_message::<ReceiveGamePacketEvent>()
            .insert_resource(self.clone())
            .add_systems(Update, forward_packets);
    }
}

fn forward_packets(tap: Res<PacketTap>, mut packets: MessageReader<ReceiveGamePacketEvent>) {
    if packets.is_empty() {
        return;
    }
    let watching = tap.watching.load(Ordering::Acquire);
    let mut pearls = watching || tap.pearls.has_any();
    for event in packets.read() {
        if relevant(&event.packet, watching, pearls, tap.texts) {
            if matches!(
                &*event.packet,
                ClientboundGamePacket::AddEntity(p) if p.entity_type == EntityKind::EnderPearl
            ) {
                tap.pearls.begin_add();
                pearls = true;
            }
            // the receiver is gone only when the program ends
            let _ = tap.tx.send(event.packet.clone());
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
                ClientboundAddEntity, ClientboundBlockUpdate, ClientboundKeepAlive,
                ClientboundRemoveEntities, ClientboundSetActionBarText, ClientboundSetTime,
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

    fn keep_alive() -> ClientboundGamePacket {
        ClientboundGamePacket::KeepAlive(ClientboundKeepAlive { id: 1 })
    }

    fn remove() -> ClientboundGamePacket {
        ClientboundGamePacket::RemoveEntities(ClientboundRemoveEntities {
            entity_ids: vec![MinecraftEntityId(7)],
        })
    }

    fn add_pearl() -> ClientboundGamePacket {
        ClientboundGamePacket::AddEntity(ClientboundAddEntity {
            id: MinecraftEntityId(7),
            uuid: uuid::Uuid::from_u128(7),
            entity_type: EntityKind::EnderPearl,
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
                    assert!(relevant(&time(1), watching, pearls, texts));
                    assert!(relevant(&add_pearl(), watching, pearls, texts));
                    assert_eq!(
                        relevant(&remove(), watching, pearls, texts),
                        watching || pearls
                    );
                    assert!(!relevant(&keep_alive(), watching, pearls, texts));
                    assert_eq!(relevant(&block_update(), watching, pearls, texts), watching);
                    assert_eq!(relevant(&action_bar(), watching, pearls, texts), texts);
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
}
