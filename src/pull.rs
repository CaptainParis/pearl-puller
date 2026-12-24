//! Running one pull job: walk over, flip the trapdoor, confirm.
//!
//! Confirmation runs on what the server says, never on our own clock, our
//! world copy or predictions: server ticks come from `SetTime` packets, a
//! click counts as answered when its `UseItemOn` sequence is acked
//! (`BlockChangedAck`), the trapdoor state is the last one the server sent,
//! and the pearl is gone only when the server sends `RemoveEntities` for it.
//! A disconnect or world change during a job fails it.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use azalea::{
    BlockPos, Vec3,
    block::BlockState,
    core::entity_id::MinecraftEntityId,
    pathfinder::{PathfinderOpts, goals::Goal},
    prelude::*,
    protocol::packets::game::ClientboundGamePacket,
};
use parking_lot::Mutex;
use tokio::{sync::broadcast::error::RecvError, time::Instant};

use crate::{
    act,
    config::HomePos,
    request::{Hold, Job},
};

/// Whether `player` is in the tab list, read in place (`Client::tab_list`
/// copies the whole map).
pub fn online(bot: &Client, player: uuid::Uuid) -> bool {
    bot.component::<azalea::local_player::TabList>()
        .is_ok_and(|t| t.contains_key(&player))
}

/// `player`'s name from the tab list, read in place.
pub fn name_of(bot: &Client, player: uuid::Uuid) -> Option<String> {
    let tab = bot.component::<azalea::local_player::TabList>().ok()?;
    tab.get(&player).map(|p| p.profile.name.clone())
}

/// Give up on the clicking this long after it started, whatever the server
/// says.
pub const WALL_CAP: Duration = Duration::from_secs(30);
/// Server ticks between an ack and a retry, counted from the first time
/// update after the ack. The server sends time every 20 ticks, so a retry
/// really comes 20 to 40 ticks after the ack.
pub const RETRY_AFTER_TICKS: u64 = 10;
/// Server ticks the owner must stay online after their pearl was removed
/// for it to count as our pull. Same pattern as the registry's delete rule.
pub const OWNER_CONFIRM_TICKS: u64 = crate::registry::REMOVAL_CONFIRM_TICKS;
/// Client ticks after the pearl's removal that also confirm the pull while
/// the owner stays online. A logout removes the pearl and the owner's tab
/// entry in the same server tick, so both arrive together: half a second is
/// plenty, and it doesn't wait for the server's time update (sent every 20
/// ticks), which made the confirmation take 1 to 2 s.
pub const OWNER_CONFIRM_CLIENT_TICKS: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// The server removed the pearl entity after our click.
    Pulled,
    Failed(Reason),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reason {
    OwnerOffline,
    Unreachable,
    /// The pearl didn't show up at the chamber (the chamber is kept).
    PearlMissing,
    /// We left the world (kick, disconnect, respawn, dimension change).
    Disconnected,
    /// The trapdoor flipped but the pearl stayed.
    Flipped,
    /// Every allowed click was answered and the trapdoor never moved.
    NoChange,
    /// The server didn't answer in time.
    Stuck,
    /// The pearl went, but so did its owner: a logout, not our pull.
    OwnerLeft,
    /// A person attached to the bot and took control.
    Attached,
    /// An armed pull: the owner didn't join (or their pearl didn't show up)
    /// before the arm ran out.
    Expired,
    /// A standby that was never fired ran out.
    StandbyExpired,
    /// The owner cancelled their armed pull or standby before it clicked.
    Cancelled,
}

impl Reason {
    /// How a hold that ran out ends: a standby nobody fired, or an armed
    /// pull whose owner didn't come.
    pub fn ran_out(standby: bool) -> Self {
        if standby {
            Reason::StandbyExpired
        } else {
            Reason::Expired
        }
    }
}

/// Where a running job is, for the API's status.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    Walking,
    /// At the chamber. An armed pull waits here for the owner to join.
    Ready,
    /// Clicking the trapdoor.
    Pulling,
}

impl Phase {
    pub fn key(self) -> &'static str {
        match self {
            Phase::Walking => "walking",
            Phase::Ready => "ready",
            Phase::Pulling => "pulling",
        }
    }
}

impl Reason {
    /// Stable name for the API.
    pub fn key(self) -> &'static str {
        match self {
            Reason::OwnerOffline => "owner_offline",
            Reason::Unreachable => "unreachable",
            Reason::PearlMissing => "pearl_missing",
            Reason::Disconnected => "disconnected",
            Reason::Flipped => "flipped",
            Reason::NoChange => "no_change",
            Reason::Stuck => "stuck",
            Reason::OwnerLeft => "owner_left",
            Reason::Attached => "attached",
            Reason::Expired => "expired",
            Reason::StandbyExpired => "standby_expired",
            Reason::Cancelled => "cancelled",
        }
    }
}

impl Outcome {
    /// The reason in words, without the `failed: ` of [`Self::message`].
    pub fn text(self) -> &'static str {
        self.message().trim_start_matches("failed: ")
    }

    pub fn message(self) -> &'static str {
        match self {
            Outcome::Pulled => "pulled",
            Outcome::Failed(reason) => match reason {
                Reason::OwnerOffline => "failed: you went offline",
                Reason::Unreachable => "failed: can't reach your chamber",
                Reason::PearlMissing => "failed: pearl gone",
                Reason::Disconnected => "failed: I lost the connection, try again",
                Reason::Flipped => "failed: trapdoor flipped, pearl didn't go",
                Reason::NoChange => "failed: trapdoor didn't respond, ask an admin",
                Reason::Stuck => "failed: server didn't answer in time",
                Reason::OwnerLeft => "failed: you left",
                Reason::Attached => "failed: bot is being controlled",
                Reason::Expired => "failed: you didn't rejoin in time",
                Reason::StandbyExpired => "failed: your standby ran out",
                Reason::Cancelled => "failed: cancelled",
            },
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Wait,
    /// Click the trapdoor now, then call [`Verify::clicked`].
    Click,
    Done(Outcome),
}

/// Decides when to click and when the pull is over. Feed it server events,
/// then [`poll`](Self::poll). `S` is the trapdoor's block state, compared
/// for equality only.
pub struct Verify<S> {
    before: S,
    trapdoor: S,
    max_clicks: u32,
    flip_ticks: u64,
    clicks: u32,
    /// The prediction sequence before our last click; an ack above it
    /// answers that click.
    unacked_floor: Option<u32>,
    /// The first server time received after the last click was acked.
    acked_at: Option<u64>,
    server_time: Option<u64>,
    pearl_gone: bool,
    /// The first server time received after the pearl was removed.
    removed_at: Option<u64>,
    /// Client ticks seen since the pearl's removal.
    ticks_since_removal: u32,
    owner_left: bool,
}

impl<S: PartialEq + Copy> Verify<S> {
    /// `before` must be the server's state of the trapdoor. `flip_ticks` is
    /// how many server ticks to wait for the pearl once the trapdoor moved.
    pub fn new(before: S, max_clicks: u32, flip_ticks: u64) -> Self {
        Self {
            before,
            trapdoor: before,
            max_clicks,
            flip_ticks,
            clicks: 0,
            unacked_floor: None,
            acked_at: None,
            server_time: None,
            pearl_gone: false,
            removed_at: None,
            ticks_since_removal: 0,
            owner_left: false,
        }
    }

    #[cfg(test)]
    pub fn clicks(&self) -> u32 {
        self.clicks
    }

    pub fn clicked(&mut self, seq_floor: u32) {
        self.clicks += 1;
        self.unacked_floor = Some(seq_floor);
        self.acked_at = None;
    }

    /// Only time that moves forward counts, so feeding the same update
    /// twice is harmless.
    pub fn on_server_time(&mut self, game_time: u64) {
        if self.server_time.is_some_and(|t| game_time <= t) {
            return;
        }
        self.server_time = Some(game_time);
        if self.clicks > 0 && self.unacked_floor.is_none() && self.acked_at.is_none() {
            self.acked_at = Some(game_time);
        }
        if self.pearl_gone && self.removed_at.is_none() {
            self.removed_at = Some(game_time);
        }
    }

    /// One client tick passed.
    pub fn on_client_tick(&mut self) {
        if self.pearl_gone {
            self.ticks_since_removal = self.ticks_since_removal.saturating_add(1);
        }
    }

    /// Whether the owner is on the tab list now. Leaving is final: since
    /// 1.21.2 a logout also removes the pearl, so it wasn't our pull.
    pub fn on_owner_online(&mut self, online: bool) {
        self.owner_left |= !online;
    }

    pub fn on_ack(&mut self, seq: u32) {
        if self.unacked_floor.is_some_and(|floor| seq > floor) {
            self.unacked_floor = None;
            // start counting at the next time update, not the last one
            self.acked_at = None;
        }
    }

    pub fn on_trapdoor(&mut self, state: S) {
        self.trapdoor = state;
    }

    /// The server removed the pearl entity.
    pub fn on_pearl_removed(&mut self) {
        self.pearl_gone = true;
    }

    pub fn poll(&self, elapsed: Duration) -> Step {
        if self.owner_left {
            return Step::Done(Outcome::Failed(if self.clicks == 0 {
                Reason::OwnerOffline
            } else {
                Reason::OwnerLeft
            }));
        }
        if self.pearl_gone {
            // a pull only if the owner is still online about 20 server ticks
            // later (counted from the first time update after the removal);
            // nothing is clicked meanwhile
            let confirmed = self
                .removed_at
                .zip(self.server_time)
                .is_some_and(|(r, now)| now - r >= OWNER_CONFIRM_TICKS)
                || self.ticks_since_removal >= OWNER_CONFIRM_CLIENT_TICKS;
            return match self.clicks {
                0 => Step::Done(Outcome::Failed(Reason::PearlMissing)),
                _ if confirmed || elapsed >= WALL_CAP => Step::Done(Outcome::Pulled),
                _ => Step::Wait,
            };
        }
        if elapsed >= WALL_CAP {
            return Step::Done(Outcome::Failed(Reason::Stuck));
        }
        if self.clicks == 0 {
            return Step::Click;
        }
        // the last click is unanswered (or no server time has passed since
        // the ack): clicking again could toggle the trapdoor back once the
        // server catches up
        let (None, Some(acked_at), Some(now)) =
            (self.unacked_floor, self.acked_at, self.server_time)
        else {
            return Step::Wait;
        };
        let since = now - acked_at;
        if self.trapdoor != self.before {
            // it moved, never click it again; give the pearl time to go
            return if since >= self.flip_ticks {
                Step::Done(Outcome::Failed(Reason::Flipped))
            } else {
                Step::Wait
            };
        }
        if since < RETRY_AFTER_TICKS {
            Step::Wait
        } else if self.clicks < self.max_clicks {
            Step::Click
        } else {
            Step::Done(Outcome::Failed(Reason::NoChange))
        }
    }
}

/// The most real time to wait for it (the server's time updates may not
/// come).
const PEARL_WAIT: Duration = Duration::from_secs(15);
/// Server ticks to wait for a pearl that isn't in our world when we arrive.
pub const ARRIVAL_WAIT_TICKS: u64 = 40;

/// Waits up to [`ARRIVAL_WAIT_TICKS`] of server time for the pearl, counted
/// from the first time update received after arrival.
pub struct ArrivalWait {
    at_arrival: Option<u64>,
    first_after: Option<u64>,
}

impl ArrivalWait {
    pub fn new(time_at_arrival: Option<u64>) -> Self {
        Self {
            at_arrival: time_at_arrival,
            first_after: None,
        }
    }

    /// Feed whether the pearl is in our world and the latest server time.
    /// Only time updates after arrival count.
    pub fn step(&mut self, pearl_here: bool, time: Option<u64>) -> Arrival {
        if pearl_here {
            return Arrival::Here;
        }
        let Some(t) = time.filter(|&t| self.at_arrival.is_none_or(|a| t > a)) else {
            return Arrival::Wait;
        };
        let first = *self.first_after.get_or_insert(t);
        if t.saturating_sub(first) < ARRIVAL_WAIT_TICKS {
            Arrival::Wait
        } else {
            Arrival::Missing
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Arrival {
    /// Go on to click.
    Here,
    Wait,
    Missing,
}

/// The trapdoor and pearl of the running job, as the server reports them.
pub struct Watch {
    pub trapdoor: BlockPos,
    pub pearl: MinecraftEntityId,
    pub state: Option<BlockState>,
    pub pearl_removed: bool,
}

/// What the server last told us, filled in from packets by the event
/// handler and read by the running job.
/// `SetTime`s kept for the TPS estimate: about 10 s of them.
const TPS_SAMPLES: usize = 11;

#[derive(Default)]
pub struct ServerView {
    /// Bumped whenever our world goes away (login, respawn, dimension
    /// change, disconnect); a job that sees it change fails.
    pub generation: u64,
    pub game_time: Option<u64>,
    /// Recent `SetTime`s (server tick, when it came), for [`Self::tps`].
    time_samples: std::collections::VecDeque<(u64, std::time::Instant)>,
    pub last_ack: Option<u32>,
    pub watch: Option<Watch>,
    watching: Arc<AtomicBool>,
}

impl ServerView {
    /// Shared flag raised while a pull is confirming.
    pub fn watching_flag(&self) -> Arc<AtomicBool> {
        self.watching.clone()
    }

    pub fn set_watch(&mut self, watch: Watch) {
        self.watch = Some(watch);
        self.watching.store(true, Ordering::Release);
    }

    pub fn clear_watch(&mut self) {
        self.watch = None;
        self.watching.store(false, Ordering::Release);
    }

    /// Forget everything tied to the old world. The block-interaction
    /// sequence restarts at 0 on join, so old acks must go too.
    pub fn reset(&mut self) {
        self.generation += 1;
        self.game_time = None;
        self.time_samples.clear();
        self.last_ack = None;
        self.clear_watch();
    }

    fn time_sample(&mut self, game_time: u64, at: std::time::Instant) {
        if self
            .time_samples
            .back()
            .is_some_and(|&(t, _)| game_time <= t)
        {
            return;
        }
        if self.time_samples.len() >= TPS_SAMPLES {
            self.time_samples.pop_front();
        }
        self.time_samples.push_back((game_time, at));
    }

    /// The server's ticks a second over the last few `SetTime`s (sent once a
    /// second of server time), 1 to 20; `None` until 3 s of them came.
    pub fn tps(&self) -> Option<f64> {
        let (&(t0, a0), &(t1, a1)) = (self.time_samples.front()?, self.time_samples.back()?);
        let secs = a1.duration_since(a0).as_secs_f64();
        (secs >= 3.0).then(|| ((t1 - t0) as f64 / secs).clamp(1.0, 20.0))
    }

    /// Returns true if the packet replaced our world.
    pub fn on_packet(&mut self, packet: &ClientboundGamePacket) -> bool {
        let watch = self.watch.as_mut();
        match packet {
            ClientboundGamePacket::Login(_) | ClientboundGamePacket::Respawn(_) => {
                self.reset();
                return true;
            }
            ClientboundGamePacket::SetTime(p) => {
                self.game_time = Some(p.game_time);
                self.time_sample(p.game_time, std::time::Instant::now());
            }
            ClientboundGamePacket::BlockChangedAck(p) => {
                self.last_ack = Some(self.last_ack.map_or(p.seq, |a| a.max(p.seq)));
            }
            ClientboundGamePacket::BlockUpdate(p) => {
                if let Some(w) = watch.filter(|w| w.trapdoor == p.pos) {
                    w.state = Some(p.block_state);
                }
            }
            ClientboundGamePacket::SectionBlocksUpdate(p) => {
                if let Some(w) = watch.filter(|w| {
                    azalea::core::position::ChunkSectionPos::from(w.trapdoor) == p.section_pos
                }) {
                    for s in p
                        .states
                        .iter()
                        .filter(|s| p.section_pos + s.pos == w.trapdoor)
                    {
                        w.state = Some(s.state);
                    }
                }
            }
            ClientboundGamePacket::RemoveEntities(p) => {
                if let Some(w) = watch.filter(|w| p.entity_ids.contains(&w.pearl)) {
                    w.pearl_removed = true;
                }
            }
            _ => {}
        }
        false
    }
}

/// Walk somewhere within `reach` of `pos`. False if we didn't get there by
/// the deadline.
pub async fn goto_near(bot: &Client, pos: BlockPos, reach: f64, deadline: Instant) -> bool {
    let in_reach = |bot: &Client, slack: f64| {
        bot.eye_position()
            .is_ok_and(|eye| eye.distance_to(pos.center()) <= reach + slack)
    };
    // already there: starting the pathfinder costs a tick or two
    if in_reach(bot, 0.0) {
        return true;
    }
    let goal = WithinReach { pos, reach };
    // never break or place blocks on the way: the chamber, its glass and
    // the floor around it are the owner's
    let opts = PathfinderOpts::new()
        .retry_on_no_path(false)
        .allow_mining(false);
    if tokio::time::timeout_at(deadline, bot.goto_with_opts(goal, opts))
        .await
        .is_err()
    {
        bot.stop_pathfinding();
        return false;
    }
    in_reach(bot, 0.5)
}

/// Standing where the eyes are within `reach` of the block's centre. Unlike
/// `ReachBlockPosGoal` it needs no clear line of sight: the server takes a
/// click on a block it can't see, so a trapdoor in the water under a second
/// trapdoor (or behind glass) is clicked through it, and nothing gets mined
/// to see it.
#[derive(Debug)]
struct WithinReach {
    pos: BlockPos,
    reach: f64,
}

impl Goal for WithinReach {
    fn heuristic(&self, n: BlockPos) -> f32 {
        let d = self
            .pos
            .center()
            .distance_to(n.center_bottom().up(EYE_HEIGHT));
        (d - self.reach).max(0.0) as f32
    }

    fn success(&self, n: BlockPos) -> bool {
        n.center_bottom()
            .up(EYE_HEIGHT)
            .distance_to(self.pos.center())
            <= self.reach
    }
}

const EYE_HEIGHT: f64 = 1.62;

/// Horizontal arrival radius for sub-block home positioning.
pub const HOME_ALIGN_EPS: f64 = 0.08;
/// Vertical tolerance for home (accommodates bottom slabs, carpets, etc.).
pub const HOME_Y_EPS: f64 = 0.6;
const HOME_COARSE_DIST: f64 = 1.5;
const HOME_ALIGN_TIMEOUT: Duration = Duration::from_secs(4);
const HOME_ALIGN_STALL_TICKS: u32 = 12;

/// Reach a block near an exact sub-block `target`: allows stopping on a
/// supporting neighbor block even when `target` sits on the edge hanging over air.
#[derive(Debug)]
struct HomeApproachGoal {
    target: Vec3,
}

impl Goal for HomeApproachGoal {
    fn heuristic(&self, n: BlockPos) -> f32 {
        let c = n.center_bottom();
        ((c.x - self.target.x).hypot(c.z - self.target.z) - 1.1).max(0.0) as f32
            + (c.y - self.target.y).abs() as f32
    }

    fn success(&self, n: BlockPos) -> bool {
        let c = n.center_bottom();
        (c.y - self.target.y).abs() <= HOME_Y_EPS
            && (c.x - self.target.x).powi(2) + (c.z - self.target.z).powi(2) <= 1.2 * 1.2
    }
}

/// Restores walking and crouching when sub-block alignment finishes or is cancelled.
struct StopAlign(Client);

impl Drop for StopAlign {
    fn drop(&mut self) {
        self.0.walk(azalea::WalkDirection::None);
        let _ = self.0.set_crouching(false);
    }
}

/// Walk carefully (crouching so vanilla edge-guard prevents falling off ledges)
/// onto an exact sub-block `target` position.
pub async fn align_to_pos(bot: &Client, target: Vec3, deadline: Instant) -> bool {
    let Ok(pos) = bot.position() else {
        return false;
    };
    let mut best_dist = (target.x - pos.x).hypot(target.z - pos.z);
    if best_dist <= HOME_ALIGN_EPS && (target.y - pos.y).abs() <= HOME_Y_EPS {
        return true;
    }
    let _stop = StopAlign(bot.clone());
    bot.walk(azalea::WalkDirection::None);
    let _ = bot.set_crouching(true);
    bot.wait_ticks(1).await;

    let align_deadline = deadline.min(Instant::now() + HOME_ALIGN_TIMEOUT);
    let mut stall_ticks = 0u32;
    loop {
        let Ok(pos) = bot.position() else {
            return false;
        };
        let dx = target.x - pos.x;
        let dz = target.z - pos.z;
        let dist = dx.hypot(dz);
        let dy = (target.y - pos.y).abs();
        if dist <= HOME_ALIGN_EPS && dy <= HOME_Y_EPS {
            return true;
        }
        if Instant::now() >= align_deadline || dy > 1.5 {
            return dist <= HOME_COARSE_DIST && dy <= HOME_Y_EPS;
        }
        if dist + 0.01 < best_dist {
            best_dist = dist;
            stall_ticks = 0;
        } else {
            stall_ticks += 1;
            if stall_ticks >= HOME_ALIGN_STALL_TICKS {
                return dist <= HOME_COARSE_DIST && dy <= HOME_Y_EPS;
            }
        }
        if let Ok(eye) = bot.eye_position() {
            bot.look_at(Vec3::new(target.x, eye.y, target.z));
        }
        bot.walk(azalea::WalkDirection::Forward);
        bot.wait_ticks(1).await;
    }
}

/// Walk back to an exact sub-block `home`: pathfinds near it if far away, then
/// aligns onto the exact coordinates while crouching to guard block edges.
pub async fn goto_home(bot: &Client, home: HomePos, deadline: Instant) -> bool {
    let target = home.vec3();
    let Ok(pos) = bot.position() else {
        return false;
    };
    let h_dist = (target.x - pos.x).hypot(target.z - pos.z);
    let dy = (target.y - pos.y).abs();
    if h_dist <= HOME_ALIGN_EPS && dy <= HOME_Y_EPS {
        return true;
    }
    if h_dist > HOME_COARSE_DIST || dy > HOME_Y_EPS {
        let goal = HomeApproachGoal { target };
        let opts = PathfinderOpts::new()
            .retry_on_no_path(false)
            .allow_mining(false);
        if tokio::time::timeout_at(deadline, bot.goto_with_opts(goal, opts))
            .await
            .is_err()
        {
            bot.stop_pathfinding();
            return false;
        }
        let Ok(pos) = bot.position() else {
            return false;
        };
        if (target.x - pos.x).hypot(target.z - pos.z) > 2.5 || (target.y - pos.y).abs() > 1.5 {
            return false;
        }
    }
    align_to_pos(bot, target, deadline).await
}

pub struct PullOpts {
    pub reach: f64,
    pub max_clicks: u32,
    pub verify_ticks: u64,
}

/// Resolves on the first tick our world is no longer the one of
/// `generation` (or the connection is gone).
async fn world_changed(bot: &Client, server: &Mutex<ServerView>, generation: u64) {
    let mut ticks = bot.get_tick_broadcaster();
    loop {
        if server.lock().generation != generation {
            return;
        }
        if let Err(RecvError::Closed) = ticks.recv().await {
            return;
        }
    }
}

/// Walk to the chamber. Fails `Disconnected` if our world changes on the way.
async fn walk(
    bot: &Client,
    server: &Mutex<ServerView>,
    chamber: BlockPos,
    generation: u64,
    reach: f64,
    deadline: Instant,
) -> Result<(), Reason> {
    if server.lock().generation != generation {
        return Err(Reason::Disconnected);
    }
    tokio::select! {
        arrived = goto_near(bot, chamber, reach, deadline) => {
            if arrived { Ok(()) } else { Err(Reason::Unreachable) }
        }
        () = world_changed(bot, server, generation) => {
            bot.stop_pathfinding();
            Err(Reason::Disconnected)
        }
    }
}

/// On arrival the pearl may not be in our world yet; wait for it.
async fn wait_for_pearl(
    bot: &Client,
    job: &Job,
    server: &Mutex<ServerView>,
    generation: u64,
) -> Result<MinecraftEntityId, Reason> {
    // its own time: the walk may have used up the job's deadline
    let deadline = Instant::now() + PEARL_WAIT;
    let mut ticks = bot.get_tick_broadcaster();
    let mut wait = ArrivalWait::new(server.lock().game_time);
    loop {
        let time = {
            let s = server.lock();
            if s.generation != generation {
                return Err(Reason::Disconnected);
            }
            s.game_time
        };
        let pearl = bot.entity_by_uuid(job.pearl_uuid);
        let pearl = pearl.and_then(|e| e.minecraft_id().ok());
        match (wait.step(pearl.is_some(), time), pearl) {
            (Arrival::Here, Some(pearl)) => return Ok(pearl),
            (Arrival::Missing, _) => return Err(Reason::PearlMissing),
            _ => {}
        }
        match tokio::time::timeout_at(deadline, ticks.recv()).await {
            Err(_) => return Err(Reason::PearlMissing),
            Ok(Err(RecvError::Closed)) => return Err(Reason::Disconnected),
            Ok(_) => {}
        }
    }
}

/// Held job at its chamber: wait for owner and pearl; the hold's end is read every tick.
async fn wait_for_owner(
    bot: &Client,
    job: &Job,
    hold: &Hold,
    server: &Mutex<ServerView>,
    generation: u64,
) -> Result<MinecraftEntityId, Reason> {
    let mut ticks = bot.get_tick_broadcaster();
    let mut arrival: Option<ArrivalWait> = None;
    loop {
        let time = {
            let s = server.lock();
            if s.generation != generation {
                return Err(Reason::Disconnected);
            }
            s.game_time
        };
        if let Some(reason) = hold_end(hold, std::time::Instant::now()) {
            return Err(reason);
        }
        let h = hold.get();
        let online = online(bot, job.uuid);
        if h.standby && !online {
            hold.to_arm();
        }
        if online && (!h.standby || h.fire) {
            let pearl = bot
                .entity_by_uuid(job.pearl_uuid)
                .and_then(|e| e.minecraft_id().ok());
            let wait = arrival.get_or_insert_with(|| ArrivalWait::new(time));
            match (wait.step(pearl.is_some(), time), pearl) {
                (Arrival::Here, Some(pearl)) => return Ok(pearl),
                (Arrival::Missing, _) => return Err(Reason::PearlMissing),
                _ => {}
            }
        } else {
            // offline (or a standby not fired yet): wait for the next join
            arrival = None;
        }
        // a timeout only means the hold may be over: checked at the top
        let until = Instant::from_std(h.until);
        if let Ok(Err(RecvError::Closed)) = tokio::time::timeout_at(until, ticks.recv()).await {
            return Err(Reason::Disconnected);
        }
    }
}

/// How a hold stands at `now`: `Some` once it is over (cancelled, or run
/// out).
fn hold_end(hold: &Hold, now: std::time::Instant) -> Option<Reason> {
    let h = hold.get();
    if h.cancelled {
        Some(Reason::Cancelled)
    } else if now >= h.until {
        Some(Reason::ran_out(h.standby))
    } else {
        None
    }
}

/// Resolves when the hold is over, with why: on the first tick it is
/// cancelled, or at its end (read anew each tick: the API can extend it).
/// The walk to the chamber ends with it, so a hold that ran out on the way
/// doesn't keep the bot walking until the job's own deadline.
async fn hold_ended(bot: &Client, hold: &Hold) -> Reason {
    let mut ticks = bot.get_tick_broadcaster();
    loop {
        if let Some(reason) = hold_end(hold, std::time::Instant::now()) {
            return reason;
        }
        let until = Instant::from_std(hold.get().until);
        // a timeout only means the hold may be over: checked at the top
        if let Ok(Err(RecvError::Closed)) = tokio::time::timeout_at(until, ticks.recv()).await {
            // disconnected: the walk reports it
            return std::future::pending().await;
        }
    }
}

/// Run a job unless `attached` resolves first: then the job is dropped
/// where it is and ends as `Failed(Attached)` (the client has control; the
/// bot must not walk or click).
pub async fn unless_attached(
    job: impl Future<Output = Outcome>,
    attached: impl Future<Output = ()>,
) -> Outcome {
    before_attach(job, attached)
        .await
        .unwrap_or(Outcome::Failed(Reason::Attached))
}

/// Run `f` unless `attached` resolves first (`None`: the attach won and
/// `f` was dropped where it was).
pub async fn before_attach<T>(
    f: impl Future<Output = T>,
    attached: impl Future<Output = ()>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = attached => None,
        out = f => Some(out),
    }
}

/// Run one job; a held job holds at the chamber until owner/pearl/fire allow the click.
pub async fn run(
    bot: &Client,
    job: &Job,
    opts: &PullOpts,
    server: &Mutex<ServerView>,
    deadline: Instant,
    phase: &(dyn Fn(Phase) + Sync),
) -> Outcome {
    use Outcome::Failed;
    let generation = server.lock().generation;
    let online = |bot: &Client| online(bot, job.uuid);
    let hold = job.hold.as_deref();
    if let Some(reason) = hold.and_then(|h| hold_end(h, std::time::Instant::now())) {
        return Failed(reason);
    }
    if hold.is_none() && !online(bot) {
        return Failed(Reason::OwnerOffline);
    }
    phase(Phase::Walking);
    let walked = match hold {
        Some(h) => tokio::select! {
            walked = walk(bot, server, job.trapdoor, generation, opts.reach, deadline) => walked,
            reason = hold_ended(bot, h) => {
                bot.stop_pathfinding();
                Err(reason)
            }
        },
        None => walk(bot, server, job.trapdoor, generation, opts.reach, deadline).await,
    };
    if let Err(reason) = walked {
        if reason == Reason::Unreachable
            && let Some(end) = hold.and_then(|h| hold_end(h, std::time::Instant::now()))
        {
            return Failed(end);
        }
        return Failed(reason);
    }
    phase(Phase::Ready);
    let pearl = match hold {
        Some(h) => wait_for_owner(bot, job, h, server, generation).await,
        None => wait_for_pearl(bot, job, server, generation).await,
    };
    let pearl = match pearl {
        Ok(pearl) => pearl,
        Err(reason) => return Failed(reason),
    };
    // a hold may have waited past the job's deadline: the clicking gets its
    // own time
    let deadline = if hold.is_some() {
        deadline.max(Instant::now() + WALL_CAP)
    } else {
        deadline
    };
    if !online(bot) {
        return Failed(Reason::OwnerOffline);
    }
    if hold.is_some_and(|h| !h.start_clicking()) {
        return Failed(Reason::Cancelled);
    }
    // Our world copy only holds server data here (chunk data and block
    // updates): `block_interact` sends the click without predicting a new
    // block state, so this is the server's state before our first click.
    let before = bot
        .world()
        .ok()
        .and_then(|w| w.read().get_block_state(job.trapdoor));
    let Some(before) = before else {
        return Failed(Reason::Unreachable);
    };
    {
        let mut s = server.lock();
        if s.generation != generation {
            return Failed(Reason::Disconnected);
        }
        s.set_watch(Watch {
            trapdoor: job.trapdoor,
            pearl,
            state: None,
            pearl_removed: false,
        });
    }
    let _clear_watch = act::OnDrop::new(|| server.lock().clear_watch());
    // only now that the watch is in: a removal that came after the pearl
    // was found and before the watch stood went by unseen, and the click
    // would flip the trapdoor of an empty chamber
    let still_here = bot
        .entity_by_uuid(job.pearl_uuid)
        .is_some_and(|e| e.minecraft_id().is_ok_and(|id| id == pearl));
    if !still_here && let Some(watch) = server.lock().watch.as_mut() {
        watch.pearl_removed = true;
    }
    phase(Phase::Pulling);
    let verify = Verify::new(before, opts.max_clicks, opts.verify_ticks);
    click_and_confirm(bot, job, verify, server, generation, deadline).await
}

/// Where one click on the trapdoor is, between the ticks of the confirm
/// loop. A player looks at a block, then clicks it, then swings: the look
/// must have reached the server before the click, and the swing follows
/// the click's packet.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hand {
    Idle,
    /// Looking at the trapdoor; the click comes when this reaches 0.
    Aiming(usize),
    /// Clicked at this sequence; the swing follows once the click is out.
    Swinging(u32),
}

/// What the hand does on a tick that wants a click.
#[derive(Debug, PartialEq)]
enum Move {
    /// Look at the trapdoor (and start the wait for the click).
    Aim,
    Wait,
    Click,
}

impl Hand {
    /// The move for a tick that wants a click, and the hand after it. A
    /// `Click` leaves the hand as it is: the caller sets `Swinging` with
    /// the click's sequence.
    fn wants_click(self) -> (Move, Hand) {
        match self {
            Hand::Aiming(0) => (Move::Click, self),
            Hand::Aiming(ticks) => (Move::Wait, Hand::Aiming(ticks - 1)),
            // a click whose swing never went out is over too
            Hand::Idle | Hand::Swinging(_) => (Move::Aim, Hand::Aiming(act::AIM_TICKS)),
        }
    }
}

async fn click_and_confirm(
    bot: &Client,
    job: &Job,
    mut verify: Verify<BlockState>,
    server: &Mutex<ServerView>,
    generation: u64,
    deadline: Instant,
) -> Outcome {
    let start = Instant::now();
    let mut ticks = bot.get_tick_broadcaster();
    let mut hand = Hand::Idle;
    loop {
        {
            let s = server.lock();
            let Some(watch) = s.watch.as_ref().filter(|_| s.generation == generation) else {
                return Outcome::Failed(Reason::Disconnected);
            };
            if let Some(t) = s.game_time {
                verify.on_server_time(t);
            }
            if let Some(seq) = s.last_ack {
                verify.on_ack(seq);
            }
            if let Some(state) = watch.state {
                verify.on_trapdoor(state);
            }
            if watch.pearl_removed {
                verify.on_pearl_removed();
            }
        }
        verify.on_owner_online(online(bot, job.uuid));
        verify.on_client_tick();
        if let Hand::Swinging(floor) = hand
            && act::click_sent(bot, floor)
        {
            act::swing(bot);
            hand = Hand::Idle;
        }
        let now = Instant::now();
        let elapsed = if now >= deadline {
            WALL_CAP
        } else {
            now - start
        };
        match verify.poll(elapsed) {
            Step::Wait => {}
            Step::Click => {
                let (todo, next) = hand.wants_click();
                hand = next;
                match todo {
                    Move::Aim => act::aim_at_block(bot, job.trapdoor),
                    Move::Wait => {}
                    Move::Click => {
                        let Some(floor) = act::click_floor(bot) else {
                            return Outcome::Failed(Reason::Disconnected);
                        };
                        bot.block_interact(job.trapdoor);
                        verify.clicked(floor);
                        hand = Hand::Swinging(floor);
                    }
                }
            }
            Step::Done(outcome) => return outcome,
        }
        // client ticks only wake us up; the timeout keeps the wall-clock
        // cap working if they stop
        if let Ok(Err(RecvError::Closed)) =
            tokio::time::timeout(Duration::from_secs(1), ticks.recv()).await
        {
            return Outcome::Failed(Reason::Disconnected);
        }
    }
}

#[cfg(test)]
mod tests {
    use azalea::protocol::packets::game::{
        ClientboundBlockChangedAck, ClientboundRemoveEntities, ClientboundSetTime,
    };

    use super::*;

    const CLOSED: u32 = 1;
    const OPEN: u32 = 2;

    fn failed(reason: Reason) -> Step {
        Step::Done(Outcome::Failed(reason))
    }

    /// The goal is eye distance only: a trapdoor in the water one block
    /// under another trapdoor is reached from the platform beside it,
    /// without a line of sight (and so without mining toward it).
    #[test]
    fn within_reach_is_eye_distance_only() {
        let goal = WithinReach {
            pos: BlockPos::new(8, -50, 0),
            reach: 4.0,
        };
        assert!(
            goal.success(BlockPos::new(8, -49, 2)),
            "on the platform, two blocks south"
        );
        assert!(goal.success(BlockPos::new(10, -49, 2)));
        assert!(!goal.success(BlockPos::new(8, -49, 5)), "too far");
        assert!(
            !goal.success(BlockPos::new(8, -60, 2)),
            "on the ground, below"
        );
        assert_eq!(goal.heuristic(BlockPos::new(8, -49, 2)), 0.0);
        assert!(goal.heuristic(BlockPos::new(8, -49, 20)) > 10.0);
    }

    #[test]
    fn home_approach_goal_handles_block_edges_and_slabs() {
        // hanging off the east edge of block 10 (over air at x=11)
        let goal = HomeApproachGoal {
            target: Vec3::new(11.2, 64.0, 0.5),
        };
        assert!(
            goal.success(BlockPos::new(10, 64, 0)),
            "supporting neighbor block is accepted"
        );
        assert!(goal.success(BlockPos::new(11, 64, 0)));
        assert!(!goal.success(BlockPos::new(9, 64, 0)), "too far horizontally");
        assert!(!goal.success(BlockPos::new(10, 65, 0)), "wrong y level");
        assert_eq!(goal.heuristic(BlockPos::new(10, 64, 0)), 0.0);
        assert!(goal.heuristic(BlockPos::new(5, 64, 0)) > 4.0);

        // bottom slab at y=64.5
        let slab = HomeApproachGoal {
            target: Vec3::new(10.8, 64.5, 0.5),
        };
        assert!(slab.success(BlockPos::new(10, 64, 0)));
        assert!(slab.success(BlockPos::new(10, 65, 0)));
        assert!(!slab.success(BlockPos::new(10, 63, 0)));
    }

    /// A click never comes in the tick of its look: the look goes to the
    /// server with the next tick's packets, and a click before it is one a
    /// player can't make. A retry aims again.
    #[test]
    fn a_click_waits_for_its_aim() {
        let (first, mut hand) = Hand::Idle.wants_click();
        assert_eq!(first, Move::Aim);
        let mut waited = 0;
        loop {
            let (todo, next) = hand.wants_click();
            hand = next;
            match todo {
                Move::Wait => waited += 1,
                Move::Click => break,
                Move::Aim => panic!("aimed twice"),
            }
        }
        assert_eq!(waited, act::AIM_TICKS);
        assert!(waited >= 1);
        // after the click (swing sent or not), a retry looks first again
        for after in [Hand::Idle, Hand::Swinging(7)] {
            assert_eq!(after.wants_click().0, Move::Aim);
        }
    }

    /// The walk of an armed pull ends when its hold does: cancelled, or
    /// run out at its end, which an extension moves.
    #[test]
    fn a_hold_ends_cancelled_or_run_out() {
        let now = std::time::Instant::now();
        let window = Duration::from_secs(120);
        let arm = Hold::new(now, window, false);
        assert_eq!(hold_end(&arm, now), None);
        assert_eq!(hold_end(&arm, now + window - secs(1)), None);
        assert_eq!(hold_end(&arm, now + window), Some(Reason::Expired));
        // extended a minute in: it runs out a minute later
        arm.extend(now + secs(60), window).unwrap();
        assert_eq!(hold_end(&arm, now + window), None);
        assert_eq!(hold_end(&arm, now + secs(180)), Some(Reason::Expired));
        assert!(arm.cancel());
        assert_eq!(hold_end(&arm, now), Some(Reason::Cancelled));
        let standby = Hold::new(now, window, true);
        assert_eq!(
            hold_end(&standby, now + window),
            Some(Reason::StandbyExpired)
        );
    }

    fn clicked_once() -> Verify<u32> {
        let mut v = Verify::new(CLOSED, 2, 40);
        v.on_server_time(1000);
        assert_eq!(v.poll(Duration::ZERO), Step::Click);
        v.clicked(5);
        v
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn server_freeze_never_reclicks() {
        let v = clicked_once();
        // no ack and no server time for 3+ seconds of our own clock
        for s in 0..30 {
            assert_eq!(v.poll(secs(s)), Step::Wait);
        }
    }

    #[test]
    fn server_ticks_without_ack_never_reclick() {
        let mut v = clicked_once();
        v.on_ack(5); // stale: from before our click
        for t in (1000..1200).step_by(20) {
            v.on_server_time(t);
            assert_eq!(v.poll(secs(5)), Step::Wait);
        }
    }

    #[test]
    fn retry_waits_for_server_time_after_the_ack() {
        let mut v = clicked_once();
        v.on_server_time(1019);
        // acked after the last time update: that update doesn't count
        v.on_ack(6);
        v.on_server_time(1019);
        assert_eq!(v.poll(secs(1)), Step::Wait);
        v.on_server_time(1020); // first update after the ack
        assert_eq!(v.poll(secs(1)), Step::Wait);
        v.on_server_time(1029);
        assert_eq!(v.poll(secs(1)), Step::Wait);
        v.on_server_time(1030);
        assert_eq!(v.poll(secs(1)), Step::Click);
    }

    #[test]
    fn acked_still_closed_retries_once() {
        let mut v = clicked_once();
        v.on_ack(6);
        v.on_server_time(1020);
        v.on_server_time(1040);
        assert_eq!(v.poll(secs(1)), Step::Click);
        v.clicked(6);
        // the retry is unanswered: wait, however much server time passes
        v.on_server_time(1100);
        assert_eq!(v.poll(secs(2)), Step::Wait);
        v.on_ack(7);
        v.on_server_time(1120);
        v.on_server_time(1140);
        assert_eq!(v.poll(secs(3)), failed(Reason::NoChange));
        assert_eq!(v.clicks(), 2);
    }

    #[test]
    fn acked_and_opened_is_success() {
        let mut v = clicked_once();
        v.on_trapdoor(OPEN);
        v.on_ack(6);
        v.on_server_time(1020);
        v.on_server_time(1035);
        // opened: never clicked again
        assert_eq!(v.poll(secs(1)), Step::Wait);
        v.on_pearl_removed();
        v.on_server_time(1040);
        v.on_owner_online(true);
        assert_eq!(v.poll(secs(1)), Step::Wait);
        v.on_server_time(1060);
        assert_eq!(v.poll(secs(2)), Step::Done(Outcome::Pulled));
        assert_eq!(v.clicks(), 1);
    }

    /// One click, acked, then the server removes the pearl at time 1040.
    fn removed_after_click() -> Verify<u32> {
        let mut v = clicked_once();
        v.on_ack(6);
        v.on_server_time(1020);
        v.on_pearl_removed();
        v.on_server_time(1040); // first update after the removal
        v
    }

    #[test]
    fn removal_with_owner_staying_is_pulled() {
        let mut v = removed_after_click();
        v.on_owner_online(true);
        v.on_server_time(1059);
        assert_eq!(v.poll(secs(2)), Step::Wait);
        v.on_server_time(1060);
        assert_eq!(v.poll(secs(2)), Step::Done(Outcome::Pulled));
    }

    /// Half a second of client ticks confirms it without waiting for the
    /// server's next time update; a logout seen meanwhile still wins.
    #[test]
    fn removal_is_confirmed_after_ten_client_ticks() {
        let mut v = removed_after_click();
        v.on_owner_online(true);
        for _ in 1..OWNER_CONFIRM_CLIENT_TICKS {
            v.on_client_tick();
        }
        assert_eq!(v.poll(secs(1)), Step::Wait);
        v.on_client_tick();
        assert_eq!(v.poll(secs(1)), Step::Done(Outcome::Pulled));
        let mut v = removed_after_click();
        for _ in 0..OWNER_CONFIRM_CLIENT_TICKS {
            v.on_client_tick();
        }
        v.on_owner_online(false);
        assert_eq!(v.poll(secs(1)), failed(Reason::OwnerLeft));
        // ticks before the removal don't count
        let mut v = clicked_once();
        for _ in 0..OWNER_CONFIRM_CLIENT_TICKS {
            v.on_client_tick();
        }
        v.on_ack(6);
        v.on_pearl_removed();
        assert_eq!(v.poll(secs(1)), Step::Wait);
    }

    #[test]
    fn removal_then_owner_leaving_is_not_a_pull() {
        let mut v = removed_after_click();
        v.on_owner_online(true);
        v.on_server_time(1050);
        assert_eq!(v.poll(secs(2)), Step::Wait);
        v.on_owner_online(false);
        assert_eq!(v.poll(secs(2)), failed(Reason::OwnerLeft));
        // and rejoining doesn't undo it
        v.on_owner_online(true);
        v.on_server_time(1100);
        assert_eq!(v.poll(secs(3)), failed(Reason::OwnerLeft));
    }

    #[test]
    fn opened_but_pearl_stays_fails() {
        let mut v = clicked_once();
        v.on_trapdoor(OPEN);
        v.on_ack(6);
        v.on_server_time(1020);
        v.on_server_time(1059);
        assert_eq!(v.poll(secs(2)), Step::Wait);
        v.on_server_time(1060);
        assert_eq!(v.poll(secs(2)), failed(Reason::Flipped));
    }

    #[test]
    fn wall_cap_is_stuck_and_never_clicks() {
        let mut v = clicked_once();
        assert_eq!(v.poll(WALL_CAP), failed(Reason::Stuck));
        // even when a retry would otherwise be due
        v.on_ack(6);
        v.on_server_time(1020);
        v.on_server_time(1040);
        assert_eq!(v.poll(secs(1)), Step::Click);
        assert_eq!(v.poll(WALL_CAP), failed(Reason::Stuck));
    }

    #[test]
    fn pearl_appearing_during_the_arrival_wait_goes_on_to_click() {
        let mut w = ArrivalWait::new(Some(1000));
        assert_eq!(w.step(false, Some(1000)), Arrival::Wait);
        assert_eq!(w.step(false, Some(1020)), Arrival::Wait);
        assert_eq!(w.step(false, Some(1040)), Arrival::Wait);
        assert_eq!(w.step(true, Some(1059)), Arrival::Here);
    }

    #[test]
    fn tps_comes_from_set_time_over_wall_time() {
        let mut s = ServerView::default();
        let t0 = std::time::Instant::now();
        assert_eq!(s.tps(), None);
        for i in 0..5u64 {
            // 20 server ticks every 2 s: 10 TPS
            s.time_sample(1000 + i * 20, t0 + Duration::from_secs(i * 2));
        }
        assert!((s.tps().unwrap() - 10.0).abs() < 1e-9);
        s.time_sample(1000, t0 + Duration::from_secs(20));
        assert_eq!(s.time_samples.len(), 5, "time never goes back");
        s.reset();
        assert_eq!(s.tps(), None);
    }

    #[test]
    fn pearl_never_appearing_is_missing_after_40_server_ticks() {
        let mut w = ArrivalWait::new(Some(1000));
        // our own clock and stale time don't count
        for _ in 0..200 {
            assert_eq!(w.step(false, Some(1000)), Arrival::Wait);
        }
        assert_eq!(w.step(false, None), Arrival::Wait);
        assert_eq!(w.step(false, Some(1020)), Arrival::Wait); // first update
        assert_eq!(w.step(false, Some(1059)), Arrival::Wait);
        assert_eq!(w.step(false, Some(1060)), Arrival::Missing);
    }

    #[test]
    fn pearl_gone_before_first_click_is_a_failure() {
        let mut v = Verify::new(CLOSED, 2, 40);
        v.on_pearl_removed();
        assert_eq!(v.poll(Duration::ZERO), failed(Reason::PearlMissing));
        assert_eq!(v.clicks(), 0);
    }

    /// Plays a server that acks every click right away, sends time every
    /// tick and never moves the trapdoor; the pearl goes once `gone_after`
    /// clicks were sent.
    fn simulate(max_clicks: u32, gone_after: u32) -> (Outcome, u32) {
        let mut v = Verify::new(CLOSED, max_clicks, 40);
        let mut seq = 0;
        for tick in 0..1000u64 {
            v.on_server_time(tick);
            v.on_ack(seq);
            if v.clicks() >= gone_after {
                v.on_pearl_removed();
            }
            match v.poll(Duration::from_millis(tick * 50)) {
                Step::Wait => {}
                Step::Click => {
                    v.clicked(seq);
                    seq += 1;
                }
                Step::Done(outcome) => return (outcome, v.clicks()),
            }
        }
        panic!("never finished");
    }

    #[test]
    fn max_clicks_4_pearl_gone_after_click_3() {
        assert_eq!(simulate(4, 3), (Outcome::Pulled, 3));
    }

    #[test]
    fn max_clicks_is_respected() {
        assert_eq!(simulate(1, 99), (Outcome::Failed(Reason::NoChange), 1));
        assert_eq!(simulate(4, 99), (Outcome::Failed(Reason::NoChange), 4));
    }

    fn watching() -> ServerView {
        let mut s = ServerView::default();
        s.set_watch(Watch {
            trapdoor: BlockPos::new(0, 65, 0),
            pearl: MinecraftEntityId(42),
            state: None,
            pearl_removed: false,
        });
        s
    }

    fn remove(ids: &[i32]) -> ClientboundGamePacket {
        ClientboundGamePacket::RemoveEntities(ClientboundRemoveEntities {
            entity_ids: ids.iter().map(|&i| MinecraftEntityId(i)).collect(),
        })
    }

    #[test]
    fn only_a_remove_packet_for_our_pearl_counts() {
        let mut s = watching();
        s.on_packet(&remove(&[1, 2]));
        assert!(!s.watch.as_ref().unwrap().pearl_removed);
        s.on_packet(&remove(&[7, 42]));
        assert!(s.watch.as_ref().unwrap().pearl_removed);
    }

    #[test]
    fn reset_forgets_acks_time_and_the_job() {
        let mut s = watching();
        s.on_packet(&ClientboundGamePacket::BlockChangedAck(
            ClientboundBlockChangedAck { seq: 900 },
        ));
        s.on_packet(&ClientboundGamePacket::SetTime(ClientboundSetTime {
            game_time: 5_000_000,
            day_time: 0,
            tick_day_time: true,
        }));
        assert_eq!(s.last_ack, Some(900));
        let generation = s.generation;
        s.reset();
        assert_eq!((s.last_ack, s.game_time), (None, None));
        assert!(s.watch.is_none());
        assert!(!s.watching.load(Ordering::Relaxed));
        assert_ne!(s.generation, generation);
        // a new session's low sequence numbers count again
        s.on_packet(&ClientboundGamePacket::BlockChangedAck(
            ClientboundBlockChangedAck { seq: 1 },
        ));
        assert_eq!(s.last_ack, Some(1));
    }

    #[test]
    fn dropping_watch_guard_clears_watch_and_flag() {
        let server = Arc::new(Mutex::new(ServerView::default()));
        let watching = server.lock().watching_flag();
        assert!(!watching.load(Ordering::Relaxed));
        {
            server.lock().set_watch(Watch {
                trapdoor: BlockPos::new(0, 65, 0),
                pearl: MinecraftEntityId(42),
                state: None,
                pearl_removed: false,
            });
            let _guard = act::OnDrop::new(|| server.lock().clear_watch());
            assert!(watching.load(Ordering::Relaxed));
            assert!(server.lock().watch.is_some());
        }
        assert!(!watching.load(Ordering::Relaxed));
        assert!(server.lock().watch.is_none());
    }

    #[test]
    fn owner_leaving_before_click_fails_without_clicking() {
        let mut v = Verify::new(CLOSED, 3, 40);
        v.on_owner_online(false);
        assert_eq!(v.poll(Duration::ZERO), failed(Reason::OwnerOffline));
        assert_eq!(v.clicks(), 0);
        v.on_pearl_removed();
        assert_eq!(v.poll(Duration::ZERO), failed(Reason::OwnerOffline));
    }

    #[test]
    fn owner_leaving_between_clicks_stops_retrying() {
        let mut v = Verify::new(CLOSED, 3, 40);
        v.on_server_time(100);
        v.clicked(1);
        v.on_ack(1);
        v.on_owner_online(false);
        v.on_server_time(140);
        assert_eq!(v.poll(secs(2)), failed(Reason::OwnerLeft));
        assert_eq!(v.clicks(), 1);
    }

    #[test]
    fn pearl_gone_confirms_at_wall_cap() {
        let mut v = Verify::new(CLOSED, 2, 40);
        v.clicked(1);
        v.on_pearl_removed();
        assert_eq!(v.poll(secs(1)), Step::Wait);
        assert_eq!(v.poll(WALL_CAP), Step::Done(Outcome::Pulled));
    }

    #[test]
    fn server_view_reads_block_updates_for_watched_trapdoor() {
        use azalea::core::position::{ChunkSectionBlockPos, ChunkSectionPos};
        use azalea::protocol::packets::game::{
            ClientboundBlockUpdate, ClientboundSectionBlocksUpdate,
            c_section_blocks_update::BlockStateWithPosition,
        };
        use azalea::registry::builtin::BlockKind;
        let mut s = watching();
        let td = BlockPos::new(0, 65, 0);
        let stone: BlockState = BlockKind::Stone.into();
        let open: BlockState = BlockKind::OakTrapdoor.into();
        s.on_packet(&ClientboundGamePacket::BlockUpdate(
            ClientboundBlockUpdate {
                pos: BlockPos::new(1, 65, 0),
                block_state: stone,
            },
        ));
        assert_eq!(s.watch.as_ref().unwrap().state, None);
        s.on_packet(&ClientboundGamePacket::BlockUpdate(
            ClientboundBlockUpdate {
                pos: td,
                block_state: stone,
            },
        ));
        assert_eq!(s.watch.as_ref().unwrap().state, Some(stone));
        let mut s = watching();
        s.on_packet(&ClientboundGamePacket::SectionBlocksUpdate(
            ClientboundSectionBlocksUpdate {
                section_pos: ChunkSectionPos::new(0, 4, 0),
                states: vec![BlockStateWithPosition {
                    pos: ChunkSectionBlockPos::new(0, 1, 0),
                    state: open,
                }],
            },
        ));
        assert_eq!(s.watch.as_ref().unwrap().state, Some(open));
    }

    #[test]
    fn tps_waits_for_span_clamps_and_evicts() {
        let mut s = ServerView::default();
        let t0 = std::time::Instant::now();
        s.time_sample(0, t0);
        s.time_sample(20, t0 + Duration::from_secs(2));
        assert_eq!(s.tps(), None, "under 3s span");
        s.time_sample(40, t0 + Duration::from_secs(3));
        assert!((s.tps().unwrap() - 40.0 / 3.0).abs() < 1e-9);
        let mut slow = ServerView::default();
        slow.time_sample(0, t0);
        slow.time_sample(1, t0 + Duration::from_secs(10));
        assert_eq!(slow.tps(), Some(1.0));
        let mut fast = ServerView::default();
        fast.time_sample(0, t0);
        fast.time_sample(1000, t0 + Duration::from_secs(10));
        assert_eq!(fast.tps(), Some(20.0));
        for i in 1..=20u64 {
            fast.time_sample(1000 + i * 20, t0 + Duration::from_secs(10 + i));
        }
        assert!(fast.time_samples.len() <= TPS_SAMPLES);
    }

    #[test]
    fn arrival_wait_without_initial_time_starts_on_first_update() {
        let mut w = ArrivalWait::new(None);
        assert_eq!(w.step(false, None), Arrival::Wait);
        assert_eq!(w.step(false, Some(500)), Arrival::Wait);
        assert_eq!(w.step(false, Some(539)), Arrival::Wait);
        assert_eq!(w.step(false, Some(540)), Arrival::Missing);
    }
}
