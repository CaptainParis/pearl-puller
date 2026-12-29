//! A bot that pulls ender pearls out of stasis chambers when their owners
//! ask, so they teleport back. See `README.md` in the repository root.
//!
//! Run with `cargo run --release -- [config.json]`.

mod act;
mod admin;
mod api;
mod autolog;
mod bot_api;
mod chat;
mod config;
mod detect;
mod guest;
mod idle;
mod job;
mod life;
mod messages;
mod ops;
pub use station::owner;
mod packets;
mod pilot;
mod pull;
mod registry;
mod reload;
mod request;
mod server_list;
mod settings;
#[cfg(test)]
mod sim_tests;
mod station;
mod supplies;
#[cfg(test)]
mod tests;
mod visual;
mod watch;
mod renew;
mod webhook;

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use azalea::{
    BlockPos, ClientInformation,
    client_chat::ChatPacket,
    core::entity_id::MinecraftEntityId,
    prelude::*,
    protocol::packets::game::{ClientboundAddEntity, ClientboundGamePacket},
    registry::builtin::{BlockKind, EntityKind},
};
use azalea_attach::{AttachHandle, Controller};
use bot_api::{BotApi, held_job};
use config::{AuthMode, Config};
use detect::{Cell, Tracker, find_trapdoor, is_pull_trapdoor, single_owner};
use job::{
    Home, HomeSpot, drop_stale_on_disconnect, finish, run_job, settle_home_here,
    walk_home_stoppable,
};
use parking_lot::Mutex;
use pull::Outcome;
use registry::{Chamber, LabelError, NEAR_DISTANCE, Registry};
use request::{Command, Hold, Job, Outbox, Queue, Refusal, Replies, request_pull};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};
use uuid::Uuid;
use webhook::{Event as Hook, Webhooks};

/// The longest one job may take, walking there and back included.
const JOB_DEADLINE: Duration = Duration::from_secs(90);
/// How long an armed pull or standby holds, counted from the request (or
/// from its last extension).
const ARM_WINDOW: Duration = Duration::from_secs(120);
/// Armed pulls and standbys queued or running at once (each can hold the
/// bot for [`ARM_WINDOW`], more when extended).
const MAX_ARMED: usize = 2;
/// Players whose last pull's state is kept for the API.
const MAX_PULL_STATES: usize = 512;
/// No chamber sweep this long (10 s) after a login, respawn or dimension
/// change: the new world's chunks and name are still coming in.
const SWEEP_AFTER_WORLD_TICKS: u64 = 200;

use life::{
    Backoff, gave_up, park_reconnect, restore_reconnect_delay, set_reconnect_delay,
};
#[cfg(test)]
use life::{RECONNECT_BASE, RECONNECT_MAX, STABLE_SESSION};

/// Longest wait between restock trips that keep failing or gain nothing.
const RESTOCK_WAIT_MAX: Duration = Duration::from_secs(3600);
/// The longest wait before the next restock trip after one that an attach
/// or a pull cut short.
const RESTOCK_RETRY_SOON: Duration = Duration::from_secs(30);
/// The wait before eating again after a try that didn't fill the bar, and
/// its cap.
const EAT_WAIT: Duration = Duration::from_secs(10);
const EAT_WAIT_MAX: Duration = Duration::from_secs(300);

/// `base` doubled once per failure in a row, up to `max`.
fn retry_wait(base: Duration, fails: u32, max: Duration) -> Duration {
    base.saturating_mul(2u32.saturating_pow(fails.min(16)))
        .min(max)
}

/// After a restock trip: the failed trips in a row, and the wait before the
/// next one. `gained` is `Some(true)` if the trip brought something,
/// `Some(false)` if it failed or brought nothing (the wait doubles with
/// each, counting this one), and `None` if an attach or a pull cut it
/// short: that says nothing about the barrel, so it isn't counted and the
/// next trip comes soon.
fn restock_backoff(gained: Option<bool>, fails: u32, every: Duration) -> (u32, Duration) {
    match gained {
        Some(true) => (0, every),
        Some(false) => {
            let fails = fails.saturating_add(1);
            (fails, retry_wait(every, fails, RESTOCK_WAIT_MAX))
        }
        None => (fails, every.min(RESTOCK_RETRY_SOON)),
    }
}

/// Seconds between two tries to set the server list icon while the bot's
/// skin isn't in the tab list yet; after this many the default head is
/// taken.
const ICON_TRIES: u8 = 30;

/// The server list icon, asked for once per process. The bot's skin comes
/// with its tab list entry, which may not be there yet at the first spawn.
#[derive(Default)]
struct IconRequest {
    done: bool,
    tries: u8,
}

impl IconRequest {
    /// `Some` if the icon is still to be set: whether this try is the last
    /// one (the default head is taken then, skin or not).
    fn next(&mut self) -> Option<bool> {
        if self.done {
            return None;
        }
        self.tries = self.tries.saturating_add(1);
        Some(self.tries >= ICON_TRIES)
    }
}

/// The command line: `pearl_puller [config.json] [--check | --login]`.
#[derive(Debug, Default, PartialEq)]
struct Args {
    config: Option<String>,
    check: bool,
    login: bool,
}

/// `None`: not a command line we know (show the usage). At most one config
/// file and one flag; a second file would be silently ignored otherwise,
/// and the bot would run with the wrong config.
fn parse_args(args: impl Iterator<Item = String>) -> Option<Args> {
    let (flags, mut paths): (Vec<String>, Vec<String>) = args.partition(|a| a.starts_with('-'));
    if flags.len() > 1 || paths.len() > 1 {
        return None;
    }
    let (check, login) = match flags.first().map(String::as_str) {
        None => (false, false),
        Some("--check") => (true, false),
        Some("--login") => (false, true),
        Some(_) => return None,
    };
    Some(Args {
        config: paths.pop(),
        check,
        login,
    })
}

/// A player's latest pull or arm, for the API. Labels and states only,
/// never coordinates.
#[derive(Clone, Debug)]
struct PullState {
    /// An armed pull's or standby's hold (its kind and end are read live).
    hold: Option<Arc<Hold>>,
    label: Option<String>,
    /// `queued`, `walking`, `ready`, `pulling`, `pulled`, `failed` or
    /// `expired`.
    state: &'static str,
    reason: Option<pull::Reason>,
    updated: u64,
}

impl PullState {
    fn json(&self) -> Value {
        let now = std::time::Instant::now();
        let hold = self.hold.as_ref().map(|h| h.get());
        let kind = match hold {
            None => "pull",
            Some(h) if h.standby => "standby",
            Some(_) => "arm",
        };
        json!({
            "kind": kind,
            "label": self.label,
            "state": self.state,
            "reason": self.reason.map(pull::Reason::key),
            "message": self.reason.map(|r| Outcome::Failed(r).text()),
            "expires_in": hold
                .filter(|_| matches!(self.state, "queued" | "walking" | "ready"))
                .map(|h| h.until.saturating_duration_since(now).as_secs()),
            "updated": self.updated,
        })
    }
}

#[derive(Default)]
struct Inner {
    tick: u64,
    /// The tick our world last changed (login, respawn, dimension change).
    world_since: u64,
    /// Names of API users seen in the tab list (lowercase).
    known_names: HashMap<String, Uuid>,
    tracker: Tracker,
    registry: Registry,
    queue: Queue,
    replies: Replies,
    busy: bool,
    /// The running job (its hold, if it has one, until it ends).
    running_job: Option<Job>,
    /// Where the bot waits between jobs, once settled.
    home: Option<HomeSpot>,
    /// API callers waiting for their job's outcome.
    waiters: HashMap<Uuid, oneshot::Sender<Outcome>>,
    /// Each player's last failure, until a pull works.
    last_failure: HashMap<Uuid, pull::Reason>,
    /// What the attached client's overlay shows (see [`pilot`]).
    overlay: pilot::Overlay,
    /// Every chamber trapdoor seen this run (with its dimension), so the
    /// overlay can show the ones emptied before the attach.
    known_trapdoors: HashMap<String, HashSet<BlockPos>>,
    /// The admin's changes, kept in `station.json` (see [`station`]).
    station: station::Station,
    /// `load <base name>` pulls the sender's nearest chamber.
    base_name: Option<String>,
    /// Who may attach, as configured and changed by the admin.
    attach_allow: HashSet<Uuid>,
    /// Who may only watch, as configured and changed by an owner.
    spectator_allow: HashSet<Uuid>,
    /// Spectators and the attach limits (see [`guest`]).
    guests: guest::Guests,
    /// The kill aura as configured and changed by the admin.
    auto_kill: idle::AutoKill,
    /// A `/pp reset`, `/pp setup` or `/pp restart` said once, scoped by sender.
    confirm: Option<(Option<Uuid>, String, std::time::Instant)>,
    /// When each player's last pull ended, for [`PULL_LOCKOUT`].
    last_done: HashMap<Uuid, std::time::Instant>,
    /// The last job's player, outcome and Unix time (the admin's status).
    last_pull: Option<(String, Outcome, u64)>,
    /// Pulls done and failed since the bot started.
    pulls: (u64, u64),
    /// Unix time of the last login, while connected.
    online_since: Option<u64>,
    api_started: bool,
    /// Whether a person was attached at the last tick (for the log).
    was_attached: bool,
    /// Whispers held while a person is attached.
    outbox: Outbox,
    /// No restock trip before this (an empty barrel isn't visited each tick).
    next_restock: Option<std::time::Instant>,
    /// Restock trips in a row that failed or brought nothing.
    restock_fails: u32,
    /// No eating before this.
    next_eat: Option<std::time::Instant>,
    eat_fails: u32,
    /// When the arm swings next (anti-AFK).
    next_swing: Option<std::time::Instant>,
    /// When the other anti-AFK actions are due.
    afk: idle::AfkClock,
    /// No armour click before this tick.
    armor_next: u64,
    /// No more "out of food" warnings before this.
    next_food_warning: Option<std::time::Instant>,
    /// A death between two ticks (see [`life`]).
    death: life::Death,
    /// Auto-totem and auto-kill between two ticks.
    totem: idle::Totem,
    attack: idle::Attack,
    /// How replies are written (a copy of the config's).
    chat: chat::ChatConfig,
    /// Online time and queue, for the attach listener's server list.
    session: server_list::Session,
    /// Since when the bot has been in the game without a break (for the
    /// queue texts, see [`packets::texts_quiet`]).
    game_since: Option<std::time::Instant>,
    world_gen: u64,
    /// The last chat lines (line number, unix time, text), for the admin
    /// console.
    chat_log: std::collections::VecDeque<(u64, u64, String)>,
    chat_seq: u64,
    /// Why the watchdog initiated the most recent disconnect (for logging).
    watchdog_reason: Option<String>,
    icon: IconRequest,
    /// What the server list's MOTD shows now: the phase, the bot's name
    /// and the pilot's.
    motd: Option<(server_list::Shown, String, Option<String>)>,
    /// Each player's latest pull, for the API.
    pull_states: HashMap<Uuid, PullState>,
    /// Cached own username, set on login.
    username: Option<String>,
    backoff: Backoff,
    /// A chambers file write is running.
    saving: bool,
    /// Players in the bot's view (see [`visual`]).
    visual: visual::Range,
    /// Player entities whose tab list entry isn't there yet, tried again
    /// for a moment (see [`retry_players`]).
    pending_players: Vec<PendingPlayer>,
    /// Tracking players just began: the ones already in view are listed
    /// at the next tick.
    reseed: bool,
    /// Auto disconnect between two ticks (see [`autolog`]).
    autolog: autolog::AutoState,
    /// Counts logins and disconnects: a leave that began in an earlier
    /// session is stale (see [`autolog::leave`]).
    session_id: u64,
    /// Who was online at the last look, for `stalk` (see [`watch`]).
    stalk: watch::Stalk,
    queue_watch: watch::QueueWatch,
    /// The session limit warnings given this session.
    session_warned: HashSet<u32>,
    sched: watch::Scheduler,
    /// The login's `connect` tasks wait for the game (not the queue).
    connect_tasks: bool,
}

/// Say `text` in public chat as it is (no `public_format`), with the
/// anti-spam tag if it's on.
fn announce(bot: &Client, inner: &mut Inner, attached: bool, text: &str) {
    let line = inner.chat.announce(text);
    let tick = inner.tick;
    if let Some(msg) = inner.outbox.send(attached, tick, line) {
        bot.chat(msg);
    }
}

/// Answer `player` by whisper or in public chat (as `chat` formats it),
/// now, or in its turn if the bot just said something, or after the detach
/// if a person is attached (the bot's own chat doesn't reach the server
/// meanwhile). An empty `text` sends nothing.
fn tell(bot: &Client, inner: &mut Inner, attached: bool, player: &str, text: &str, public: bool) {
    tell_prio(
        bot,
        inner,
        attached,
        (player, text, public),
        request::PRIO_ACK,
    );
}

/// [`tell`] with an outbox priority.
fn tell_prio(
    bot: &Client,
    inner: &mut Inner,
    attached: bool,
    (player, text, public): (&str, &str, bool),
    prio: u8,
) {
    if text.is_empty() {
        return;
    }
    let line = inner.chat.line(player, text, public);
    let tick = inner.tick;
    match inner.outbox.send_prio(attached, tick, line, prio) {
        Some(msg) => bot.chat(msg),
        None if inner.outbox.new_dropped() => {
            println!("too many replies waiting to go out: dropped one to {player}");
        }
        None => {}
    }
}

/// A player entity that appeared before the tab list named it.
struct PendingPlayer {
    seen: Seen,
    since: std::time::Instant,
}

/// A player entity as the packet told it.
struct Seen {
    id: i32,
    uuid: Uuid,
    position: BlockPos,
}

/// How long a player with no tab list entry is waited for: past it they
/// are an NPC or a ghost.
const PLAYER_RETRY: Duration = Duration::from_secs(3);
/// Most such players kept.
const MAX_PENDING_PLAYERS: usize = 64;

impl Inner {
    /// Whether the bot is in the game: online and not in the server's queue.
    fn in_game(&self) -> bool {
        self.session.in_game(std::time::Instant::now())
    }

    /// Whether `uuid` is a puller: owns a chamber, is being pulled or was
    /// just pulled (their chamber is gone with the pull). Someone coming
    /// into view for it is no stranger.
    fn pulls(&self, uuid: Uuid) -> bool {
        self.registry.chambers.iter().any(|c| c.owner == uuid)
            || self.running() == Some(uuid)
            || self
                .last_done
                .get(&uuid)
                .is_some_and(|t| t.elapsed() < PULL_LOCKOUT)
    }

    /// The waiting players that `name_of` knows now, with their names. The
    /// rest keep waiting, until [`PLAYER_RETRY`] is over.
    fn take_named(
        &mut self,
        now: std::time::Instant,
        name_of: impl Fn(Uuid) -> Option<String>,
    ) -> Vec<(Seen, String)> {
        let mut named = Vec::new();
        for pending in std::mem::take(&mut self.pending_players) {
            if let Some(name) = name_of(pending.seen.uuid) {
                named.push((pending.seen, name));
            } else if now.duration_since(pending.since) < PLAYER_RETRY {
                self.pending_players.push(pending);
            }
        }
        named
    }

    /// Whether a removal of players still matters: some are tracked or
    /// waited for.
    fn players_live(&self) -> bool {
        !self.visual.is_empty() || !self.pending_players.is_empty()
    }

    /// Everyone in view is gone (a new world, a lost connection): nothing
    /// is told.
    fn forget_players(&mut self) {
        self.visual.clear(std::time::Instant::now());
        self.pending_players.clear();
    }

    /// Whose job is running.
    fn running(&self) -> Option<Uuid> {
        self.running_job.as_ref().map(|j| j.uuid)
    }

    /// Home, if the bot is in its dimension. `None` from another world (or
    /// from none): the same coordinates there are somewhere else, and a
    /// walk to them would lead the bot away.
    fn home_in(&self, dimension: Option<&str>) -> Option<config::HomePos> {
        let home = self.home.as_ref()?;
        (home.dimension == dimension?).then_some(home.pos)
    }

    /// Set a player's pull state (and drop the oldest past the cap).
    fn set_pull(&mut self, player: Uuid, job: Option<&Job>, state: &'static str) {
        let reason = None;
        let updated = unix_now();
        match (self.pull_states.get_mut(&player), job) {
            (Some(p), None) => {
                p.state = state;
                p.updated = updated;
            }
            (_, job) => {
                if !self.pull_states.contains_key(&player)
                    && self.pull_states.len() >= MAX_PULL_STATES
                {
                    let oldest = self
                        .pull_states
                        .iter()
                        .min_by_key(|(_, p)| p.updated)
                        .map(|(u, _)| *u);
                    if let Some(u) = oldest {
                        self.pull_states.remove(&u);
                        self.last_failure.remove(&u);
                    }
                }
                self.pull_states.insert(
                    player,
                    PullState {
                        hold: job.and_then(|j| j.hold.clone()),
                        label: job.and_then(|j| j.label.clone()),
                        state,
                        reason,
                        updated,
                    },
                );
            }
        }
    }

    /// The next job to start: none while one runs or while a person is
    /// attached (the queue keeps its jobs until they detach).
    fn next_job(&mut self, attach_active: bool) -> Option<Job> {
        if self.busy || attach_active || self.autolog.pending.is_some() {
            return None;
        }
        self.queue.pop()
    }
}

/// The config file given on the command line, watched for changes.
static CONFIG_PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

#[derive(Clone, Component, Default)]
struct State {
    /// The running config: settings commands swap it (see [`settings`]).
    /// Read it with `cfg()`; don't keep it across an await.
    cfg: config::Live,
    /// config.json and the settings at startup, to check changes against.
    /// Swapped when config.json changes; read it with `base()`.
    base: Arc<parking_lot::RwLock<Arc<settings::Base>>>,
    inner: Arc<Mutex<Inner>>,
    server: Arc<Mutex<pull::ServerView>>,
    watching: Arc<AtomicBool>,
    /// The attach listener, if `attach` is configured.
    attach: Option<AttachHandle>,
    hooks: Webhooks,
    /// Taken while the bot eats or has its inventory open.
    hands: act::Hands,
    /// Lock-free pearl gate updated by the packet consumer task.
    pearls: packets::PearlFilter,
    /// Lock-free gate for visual range packets.
    players: packets::PlayerFilter,
    /// Lock-free gate for totem pop packets.
    events: packets::EventFilter,
    /// Lock-free gate for the queue's texts.
    texts: packets::TextFilter,
    /// When a packet from the server last came (see [`start_watchdog`]).
    clock: packets::PacketClock,
    /// The packets the bot reads ([`packets::PacketTap`]), until the task
    /// that handles them takes the receiver.
    packets: Arc<Mutex<Option<PacketsRx>>>,
    /// Who may pull (the config's `whitelist`).
    whitelist: Arc<parking_lot::RwLock<station::Whitelist>>,
    /// Held while a change of the station is written to disk with `inner`
    /// let go (see [`admin::commit`]): one change at a time, in order.
    station_tx: Arc<Mutex<()>>,
    /// Logins that failed on the sign-in (see [`renew`]).
    auth: renew::AuthWatch,
}

/// The bot's state, locked: functions that save a change to the station
/// take this, to let the lock go while the file is written.
type Guard<'a> = parking_lot::MutexGuard<'a, Inner>;

impl State {
    /// The config now: a cheap handle, no lock held.
    fn cfg(&self) -> Arc<Config> {
        self.cfg.get()
    }

    fn base(&self) -> Arc<settings::Base> {
        self.base.read().clone()
    }
}

type PacketsRx = mpsc::Receiver<Arc<ClientboundGamePacket>>;

/// Whether the admin console is on: only then are chat lines kept for it.
fn admin_console(cfg: &Config) -> bool {
    cfg.api.enabled && !cfg.api.admin_password.is_empty()
}

/// A person attached to the bot: its controller isn't the bot (the replay,
/// the handover or the person has its actuators), or a client was admitted
/// and is about to get them.
fn attach_active(bot: &Client, state: &State) -> bool {
    let Some(handle) = &state.attach else {
        return false;
    };
    handle.attached().is_some()
        || bot
            .component::<Controller>()
            .is_ok_and(|c| *c != Controller::Bot)
}

async fn wait_tick_until(bot: Client, state: State, done: impl Fn(&Client, &State) -> bool) {
    let mut ticks = bot.get_tick_broadcaster();
    loop {
        if done(&bot, &state) {
            return;
        }
        if let Err(tokio::sync::broadcast::error::RecvError::Closed) = ticks.recv().await {
            return std::future::pending().await;
        }
    }
}

/// Resolves on the first tick a job is waiting in the queue.
async fn job_queued(bot: Client, state: State) {
    wait_tick_until(bot, state, |_, s| !s.inner.lock().queue.is_empty()).await
}

/// Resolves at the first tick a person is attached (never, without attach).
async fn attach_started(bot: Client, state: State) {
    if state.attach.is_none() {
        return std::future::pending().await;
    }
    wait_tick_until(bot, state, attach_active).await
}

/// Resolves when an attach starts or a job queues.
async fn stop_on_attach_or_job(bot: Client, state: State) {
    tokio::select! {
        () = attach_started(bot.clone(), state.clone()) => {}
        () = job_queued(bot, state) => {}
    }
}

/// Chat lines kept for the admin console, and the most kept of one.
const CHAT_LOG_LINES: usize = 300;
const CHAT_LINE_BYTES: usize = 1024;

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The account from the config: offline, or Microsoft with the token cache
/// in `auth_cache` (asking to log in on a web page if it has no token).
/// `force` gets a new Minecraft token even if the cached one is still valid.
async fn account(cfg: &Config, force: bool) -> eyre::Result<Account> {
    Ok(match cfg.auth {
        AuthMode::Offline => Account::offline(&cfg.account),
        AuthMode::Microsoft => {
            // new sign-ins are the Minecraft launcher's (like ZenithProxy's);
            // a bot already signed in keeps the kind it has
            let opts = azalea::account::microsoft::MicrosoftAccountOpts {
                cache_file: Some(cfg.auth_cache.clone()),
                client_id: Some(azalea::auth::sisu::JAVA_CLIENT_ID.to_owned()),
                force_refresh: force,
                // only `--login` may ask for a sign-in on a web page: a
                // bot that runs by itself fails instead of waiting for one
                non_interactive: !force,
                ..Default::default()
            };
            Account::microsoft_with_opts(&cfg.account, opts).await?
        }
    })
}

use azalea::auth::AuthFailure as Failure;

fn auth_error_summary(e: &eyre::Report) -> String {
    match e.downcast_ref::<azalea::auth::AuthError>() {
        Some(ae) => renew::failure_summary(ae.failure()).to_owned(),
        None => e.to_string(),
    }
}

/// How a failed sign-in is handled. Anything that isn't an auth error
/// (the cache file, say) is permanent, except an old-style 429 text.
fn sign_in_failure(e: &eyre::Report) -> Failure {
    match e.downcast_ref::<azalea::auth::AuthError>() {
        Some(e) => e.failure(),
        None if e.to_string().contains("HTTP 429") => Failure::RateLimited,
        None => Failure::Permanent,
    }
}

/// Whether a failed sign-in is tried again after `Some(kind)`, or ends the
/// program (`None`). `--login` is run by a person: it never retries.
fn sign_in_retry(e: &eyre::Report, login: bool) -> Option<Failure> {
    match sign_in_failure(e) {
        _ if login => None,
        Failure::Permanent => None,
        kind => Some(kind),
    }
}

/// Resolves on SIGTERM or ctrl-c.
async fn stop_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .inspect_err(|e| eprintln!("can't watch for SIGTERM: {e}"))
        .ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = async {
            match term.as_mut() {
                Some(t) => { t.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => {}
    }
}

/// Sleeps for `d`; true if SIGTERM or ctrl-c came first. Before the bot
/// starts nothing else handles them, and as PID 1 they would be ignored.
async fn sleep_or_stop(d: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(d) => false,
        _ = stop_signal() => true,
    }
}

/// The wait before a network sign-in, 0 to 30 s, from a hash of the account:
/// the same every start, but different between the bots of one machine.
fn start_delay(account: &str) -> Duration {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(account.as_bytes());
    let n = u64::from_be_bytes(h[..8].try_into().expect("8 bytes"));
    Duration::from_millis(n % 30_000)
}

/// The account for logs: a Microsoft account is an email, kept out of them.
fn account_label(cfg: &Config) -> &str {
    if cfg.auth == AuthMode::Microsoft {
        "the Microsoft account"
    } else {
        &cfg.account
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> AppExit {
    let Some(args) = parse_args(std::env::args().skip(1)) else {
        eprintln!("usage: pearl_puller [config.json] [--check | --login]");
        std::process::exit(2);
    };
    if let Some(path) = &args.config {
        let _ = CONFIG_PATH.set(path.clone());
    }
    let (file_cfg, file_value) = Config::load_with_value(args.config.as_deref()).unwrap_or_else(|e| {
        eprintln!("bad config: {e}");
        std::process::exit(1);
    });
    let mut station = station::Station::load(&file_cfg.chambers_file).unwrap_or_else(|e| {
        eprintln!("{e} (fix or delete it)");
        std::process::exit(1);
    });
    // config.json with the admin's settings over it
    let (base, cfg) = settings::boot(file_value, &mut station, &file_cfg.chambers_file)
        .unwrap_or_else(|e| {
            eprintln!("bad config: {e}");
            std::process::exit(1);
        });
    let base = Arc::new(base);
    if args.config.is_none() {
        println!(
            "no config file given: running with the defaults (server {}, account {})",
            cfg.server,
            account_label(&cfg)
        );
    }
    for w in &cfg.warnings {
        eprintln!("warning: config: {w}");
    }
    let local = cfg.server == "localhost" || cfg.server.starts_with("127.");
    if local && cfg.auth == AuthMode::Offline && !args.check {
        eprintln!(
            "warning: the server is {} and the account is offline: fine for testing, but a \
             real server needs \"server\" (and usually \"auth\": \"microsoft\") in the config",
            cfg.server
        );
    }
    if args.check {
        // the config and the chambers file, nothing else
        if let Err(e) = Registry::load(cfg.chambers_file.clone()) {
            eprintln!("can't read {}: {e}", cfg.chambers_file.display());
            std::process::exit(1);
        }
        println!("config ok");
        std::process::exit(0);
    }
    if cfg.auth == AuthMode::Microsoft && !args.login {
        // a sign-in over the network only; a cached one needs none
        let cache = &cfg.auth_cache;
        if azalea::auth::cache::needs_sign_in(cache, &cfg.account).await {
            let delay = start_delay(&cfg.account);
            println!(
                "the sign-in needs Microsoft: waiting {:.1} s so the bots don't all ask at once",
                delay.as_secs_f32()
            );
            if sleep_or_stop(delay).await {
                std::process::exit(0);
            }
        }
    }
    let mut wait = renew::WAIT;
    let account = loop {
        let res = tokio::select! {
            r = account(&cfg, args.login) => r,
            _ = stop_signal() => std::process::exit(0),
        };
        match res {
            Ok(account) => break account,
            // exiting would make systemd or the panel sign in again in seconds and keep the
            // limit going; the Microsoft sign-in is already cached, so a retry doesn't ask again
            Err(e) => match sign_in_retry(&e, args.login) {
                None if args.login => {
                    eprintln!(
                        "can't log in as {}: {}",
                        account_label(&cfg),
                        auth_error_summary(&e)
                    );
                    std::process::exit(1);
                }
                None => {
                    eprintln!(
                        "can't log in as {}: {}\nretrying won't help: sign in again with \
                         `--login`, or check that the account owns Minecraft",
                        account_label(&cfg),
                        auth_error_summary(&e)
                    );
                    std::process::exit(1);
                }
                Some(kind) => {
                    eprintln!(
                        "can't log in as {}: {}({}); trying again in {} min",
                        account_label(&cfg),
                        if kind == Failure::RateLimited {
                            "too many sign-ins from this address "
                        } else {
                            "network or server trouble "
                        },
                        auth_error_summary(&e),
                        wait.as_secs().div_ceil(60)
                    );
                    if sleep_or_stop(wait).await {
                        std::process::exit(0);
                    }
                    wait = (wait * 2).min(renew::WAIT_MAX);
                }
            },
        }
    };
    if args.login {
        // only log in (and cache the Microsoft token), then stop
        println!("logged in as {} ({})", account.username(), account.uuid());
        std::process::exit(0);
    }
    let whitelist = Arc::new(parking_lot::RwLock::new(station::Whitelist::from_config(
        &cfg,
    )));
    let attach_allow = station.attach_allow(&cfg);
    let inner = Inner {
        base_name: station::parse_name(&cfg.base_name).ok().flatten(),
        auto_kill: cfg.auto_kill.clone(),
        attach_allow: attach_allow.clone(),
        spectator_allow: station.spectator_allow(&cfg),
        home: station.home.as_ref().map(|h| HomeSpot {
            pos: h.pos,
            dimension: h.dimension.clone(),
        }),
        station,
        registry: Registry::load(cfg.chambers_file.clone()).unwrap_or_else(|e| {
            eprintln!("can't read {}: {e}", cfg.chambers_file.display());
            std::process::exit(1);
        }),
        queue: Queue::new(cfg.queue_cap),
        replies: Replies::new(Duration::from_secs(cfg.cooldown_s)),
        chat: cfg.chat.clone(),
        ..Default::default()
    };
    println!(
        "{} chambers known; commands by whisper{}; {}",
        inner.registry.chambers.len(),
        if cfg.chat.public_commands {
            format!(" or in public chat (prefix {:?})", cfg.chat.prefix)
        } else {
            " only (public chat off)".to_owned()
        },
        match &*whitelist.read() {
            w if !w.on => "anyone may pull their own pearls".to_owned(),
            w => format!(
                "only {} whitelisted players may use the bot",
                w.players.len()
            ),
        }
    );
    if cfg.chat.public_commands && cfg.chat.prefix.is_empty() {
        eprintln!(
            "warning: chat.public_commands is on with no chat.prefix: any public line that \
             starts with a pull word (like \"home\" or \"tp\") is a command; set chat.prefix \
             (like \"!\")"
        );
    }
    let server = cfg.server.clone();
    let attach = cfg.attach.as_ref().map(config::AttachConfig::plugin);
    let view: Arc<Mutex<pull::ServerView>> = Default::default();
    let watching = view.lock().watching_flag();
    // the queue's texts are only read if something needs them
    let (tap, packets) = packets::PacketTap::new(watching.clone(), cfg.reads_queue());
    let texts = tap.texts();
    let clock = tap.clock();
    let pearls = tap.pearls();
    let players = tap.players();
    players.set_enabled(cfg.tracks_players());
    let events = tap.events();
    events.set(cfg.watches_pops());
    let auth_watch = renew::AuthWatch::default();
    let hooks = Webhooks::start(&cfg.webhooks);
    hooks.set_pings(&cfg.notify.events);
    let state = State {
        attach: attach.as_ref().map(azalea_attach::AttachPlugin::handle),
        hooks,
        cfg: config::Live::new(cfg),
        base: Arc::new(parking_lot::RwLock::new(base)),
        inner: Arc::new(Mutex::new(inner)),
        server: view,
        watching,
        hands: Default::default(),
        pearls,
        players,
        events,
        texts,
        clock,
        packets: Arc::new(Mutex::new(Some(packets))),
        whitelist,
        station_tx: Arc::default(),
        auth: auth_watch.clone(),
    };
    if let Some(handle) = &state.attach {
        handle.set_command_prefix(Some(pilot::PREFIX.to_owned()));
        handle.set_allow(attach_allow);
    }
    let cfg = state.cfg();
    guest::sync(&state, &mut state.inner.lock(), None, &cfg);
    if let (Some(handle), Some(cfg)) = (&state.attach, &cfg.attach) {
        handle.set_app_commands(cfg.app_commands());
        handle.set_chat_prefix(Some(cfg.chat_prefix.clone()));
        let offline = server_list::Phase::Offline;
        // the player name, never `cfg.account`: with a Microsoft login that
        // is the account's email address, and the MOTD is shown to anyone
        // who pings the listener
        let name = account.username();
        handle.set_motd(Some(cfg.server_list.motd(&offline, name, None)));
    }
    // the bot respawns itself (see [`life`]): after a delay, or not at all
    use azalea::app::PluginGroup;
    let mut builder = ClientBuilder::new_without_plugins()
        .add_plugins(azalea::DefaultPlugins)
        .add_plugins(
            azalea::bot::DefaultBotPlugins
                .build()
                .disable::<azalea::auto_respawn::AutoRespawnPlugin>(),
        )
        .set_handler(handle)
        .set_state(state)
        .add_plugins((tap, packets::PickOnTicks, renew::AuthWatchPlugin(auth_watch)));
    if let Some(attach) = attach {
        builder = builder.add_plugins(attach);
    }
    builder.start(account, server.as_str()).await
}

/// The whispers that tell the owners of the pulls running or queued that
/// the bot is stopping: one to each, if they are online (`online`).
fn restart_notices(inner: &Inner, text: &str, online: impl Fn(Uuid) -> bool) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    inner
        .running_job
        .iter()
        .chain(inner.queue.jobs())
        .filter(|j| online(j.uuid) && seen.insert(j.uuid))
        .map(|j| inner.chat.line(&j.player, text, false))
        .collect()
}

/// How long a stop waits for its whispers to go out.
const SHUTDOWN_TELL: Duration = Duration::from_secs(5);

/// On SIGTERM or ctrl-c: tell the owners of the pulls that are lost, then
/// exit.
fn start_shutdown(bot: &Client, state: &State) {
    let (bot, state) = (bot.clone(), state.clone());
    tokio::spawn(async move {
        stop_signal().await;
        shutdown(bot, state, 0).await;
    });
}

/// Tell the owners of the pulls that are lost, then exit with `code`
/// (`/pp restart` exits with [`ops::RESTART_EXIT`]).
async fn shutdown(bot: Client, state: State, code: i32) {
    static STOPPING: AtomicBool = AtomicBool::new(false);
    if STOPPING.swap(true, Ordering::SeqCst) {
        return;
    }
    println!("stopping");
    // an attached pilot would hold the bot's chat back
    if let Some(handle) = &state.attach
        && handle.attached().is_some()
    {
        handle.detach();
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    if !autolog::flush_saves(&state).await {
        eprintln!("couldn't save chambers before stopping");
    }
    let lines = if bot.logged_in() {
        let text = state.cfg().chat.messages.restarting.clone();
        let inner = state.inner.lock();
        restart_notices(&inner, &text, |u| pull::name_of(&bot, u).is_some())
    } else {
        Vec::new()
    };
    if !lines.is_empty() {
        let tell = async {
            for (i, line) in lines.into_iter().enumerate() {
                if i > 0 {
                    // one line a second
                    tokio::time::sleep(Duration::from_millis(1100)).await;
                }
                bot.chat(line);
            }
            // the last one goes out
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        let _ = tokio::time::timeout(SHUTDOWN_TELL, tell).await;
    }
    std::process::exit(code);
}

/// Fewer chunks to receive, keep and tick than the default 8: the bot only
/// needs its chambers around it. Applied at init and re-applied on every login.
fn apply_view_distance(bot: &Client, view_distance: u8) {
    let information = ClientInformation {
        view_distance,
        ..Default::default()
    };
    if let Err(e) = bot.set_client_information(information) {
        eprintln!("couldn't set the view distance: {e}");
    }
}

async fn handle(bot: Client, event: Event, state: State) -> eyre::Result<()> {
    match event {
        Event::Init => {
            start_packets(&bot, &state);
            start_watchdog(&bot, &state);
            start_api(&bot, &state);
            start_shutdown(&bot, &state);
            renew::start(&bot, &state);
            if let Some(path) = CONFIG_PATH.get() {
                reload::start(state.clone(), path.into());
            }
            apply_view_distance(&bot, state.cfg().view_distance);
        }
        Event::Login => {
            state.clock.touch();
            state.auth.logged_in();
            let cfg = state.cfg();
            apply_view_distance(&bot, cfg.view_distance);
            restore_reconnect_delay(&bot, cfg.auto_reconnect.base());
            let name = bot.username();
            let now = std::time::Instant::now();
            let mut inner = state.inner.lock();
            inner.username = Some(name.clone());
            inner.online_since = Some(unix_now());
            inner.session.logged_in(now);
            inner.game_since = None;
            inner.world_gen = state.texts.world_gen();
            state.texts.set_quiet(false);
            // players the packets showed before this event are listed
            inner.reseed = true;
            inner.session_id += 1;
            inner.backoff.logged_in(now);
            inner.autolog.logged_in();
            inner.stalk.reset();
            inner.queue_watch = Default::default();
            inner.session_warned.clear();
            inner.connect_tasks = true;
            inner.watchdog_reason = None;
            push_console(&mut inner, format!("[pp] connected as {name}"));
            drop(inner);
            state.hooks.send(Hook::Connected { bot: name });
        }
        Event::Spawn => try_icon(&bot, &state, &mut state.inner.lock()),
        Event::Disconnect(reason) => {
            let (session_id, was_online, has_plan) = {
                let inner = state.inner.lock();
                (
                    inner.session_id,
                    inner.online_since.is_some(),
                    inner.autolog.pending.is_some(),
                )
            };
            // a failed sign-in is read by an ECS system that may run after
            // this event was sent: give it a moment when login failed
            if !was_online && !has_plan && !state.auth.pending() {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            {
                let mut inner = state.inner.lock();
                if inner.session_id != session_id {
                    return Ok(());
                }
                state.server.lock().reset();
                inner.session_id += 1;
                inner.death = Default::default();
                let plan = inner.autolog.pending.take();
                let watchdog_reason = inner.watchdog_reason.take();
                let name = inner.username.clone().unwrap_or_else(|| bot.username());
                // a login that failed on the sign-in waits like a sign-in
                let sign_in = if plan.is_none() {
                    state.auth.rejoin()
                } else {
                    None
                };
                let reason_text = match (&plan, &sign_in, reason, watchdog_reason) {
                    (Some(p), _, _, _) => format!("auto disconnect: {}", p.message),
                    (None, Some((_, text)), _, _) => text.clone(),
                    (None, None, Some(r), _) => {
                        let s = r.to_string();
                        if s.trim().is_empty() {
                            "connection closed by server/network".to_owned()
                        } else {
                            s
                        }
                    }
                    (None, None, None, Some(w)) => w,
                    (None, None, None, None) => "connection closed by server/network".to_owned(),
                };
                state.hooks.send(Hook::Disconnected {
                    bot: name,
                    reason: Some(reason_text.clone()),
                });
                inner.tracker.clear();
                inner.registry.clear_removals();
                state.pearls.set_live(false);
                inner.forget_players();
                state.players.set_live(false);
                inner.online_since = None;
                inner.stalk.reset();
                inner.connect_tasks = false;
                inner.session.disconnected();
                inner.game_since = None;
                inner.world_gen = state.texts.world_gen();
                state.texts.set_quiet(false);
                // the weather and a pop are the old session's
                inner.autolog.new_world();
                drop_stale_on_disconnect(&state.hooks, &mut inner);
                update_server_list(&bot, &state, &mut inner);
                ops::run_event(&bot, &state, &mut inner, watch::TaskEvent::Disconnect);
                let wait = match plan {
                    Some(p) => {
                        inner.backoff.reset();
                        p.wait
                    }
                    None if sign_in.is_some() => {
                        inner.backoff.reset();
                        sign_in.as_ref().map(|(wait, text)| {
                            eprintln!("{text}");
                            *wait
                        })
                    }
                    None => {
                        let re = &state.cfg().auto_reconnect;
                        let wait = inner.backoff.down(
                            std::time::Instant::now(),
                            re.base(),
                            re.max_attempts,
                        );
                        if wait.is_none() {
                            gave_up(
                                &state,
                                inner.username.clone().unwrap_or_else(|| bot.username()),
                                re.max_attempts,
                            );
                        }
                        wait
                    }
                };
                // under the lock, so a connect asked for through the API
                // can't come between the disconnect and the wait set here
                match wait {
                    Some(wait) => {
                        let msg =
                            format!("disconnected ({reason_text}): rejoining in {}s", wait.as_secs());
                        println!("{msg}");
                        push_console(&mut inner, format!("[pp] {msg}"));
                        set_reconnect_delay(&bot, wait);
                    }
                    None => {
                        let msg = format!(
                            "disconnected ({reason_text}): staying offline (until /connect or a restart)"
                        );
                        println!("{msg}");
                        push_console(&mut inner, format!("[pp] {msg}"));
                        park_reconnect(&bot);
                    }
                }
            }
        }
        Event::ConnectionFailed(e) => {
            let mut inner = state.inner.lock();
            let re = &state.cfg().auto_reconnect;
            let wait = inner
                .backoff
                .down(std::time::Instant::now(), re.base(), re.max_attempts);
            match wait {
                Some(wait) => {
                    let msg = format!("couldn't connect ({e}): retrying in {}s", wait.as_secs());
                    println!("{msg}");
                    push_console(&mut inner, format!("[pp] {msg}"));
                    set_reconnect_delay(&bot, wait);
                }
                None => {
                    let msg = format!("couldn't connect ({e}): staying offline");
                    println!("{msg}");
                    push_console(&mut inner, format!("[pp] {msg}"));
                    gave_up(
                        &state,
                        inner.username.clone().unwrap_or_else(|| bot.username()),
                        re.max_attempts,
                    );
                    park_reconnect(&bot);
                }
            }
        }
        Event::AddPlayer(info) | Event::UpdatePlayer(info) => {
            let mut inner = state.inner.lock();
            inner
                .registry
                .set_owner_name(info.profile.uuid, &info.profile.name);
        }
        Event::Tick => on_tick(&bot, &state),
        Event::Chat(chat) => {
            if matches!(&chat, ChatPacket::System(p) if p.overlay) {
                return Ok(());
            }
            let mut text = chat.message().to_string();
            let queue_position = is_server_line(&chat, &text);
            let now = unix_now();
            if let Some(position) = queue_position {
                state
                    .inner
                    .lock()
                    .session
                    .on_text_with(&text, std::time::Instant::now(), position);
            }
            on_chat(&bot, &state, &chat, &text);
            // only the admin console reads the log
            if admin_console(&state.cfg()) {
                // a server may send huge system messages: keep the start
                text.truncate(text.floor_char_boundary(CHAT_LINE_BYTES));
                let mut inner = state.inner.lock();
                inner.chat_seq += 1;
                let seq = inner.chat_seq;
                inner.chat_log.push_back((seq, now, text));
                if inner.chat_log.len() > CHAT_LOG_LINES {
                    inner.chat_log.pop_front();
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn strip_leading_fmt(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_start();
        if let Some(rest) = trimmed.strip_prefix('§') {
            let mut chars = rest.chars();
            if chars.next().is_some() {
                s = chars.as_str();
                continue;
            }
        }
        return trimmed;
    }
}

/// Whether a chat line may tell the queue state (`Position in queue`,
/// `Connected to the server`): only a system line that isn't a player's
/// (`<Name> Position in queue: 1`), since anyone can say it in chat. The
/// action bar and the tab list header have their own path (packets).
fn is_server_line(chat: &ChatPacket, text: &str) -> Option<Option<u32>> {
    let ChatPacket::System(p) = chat else {
        return None;
    };
    if p.overlay {
        return None;
    }
    if chat::split(chat).0.is_some() {
        return None;
    }
    for line in text.lines() {
        let clean = strip_leading_fmt(line);
        let is_queue = clean
            .get(.."position in queue".len())
            .is_some_and(|head| head.eq_ignore_ascii_case("position in queue"));
        let is_connected = clean.starts_with("Connected to the server");
        if is_queue || is_connected {
            return Some(server_list::queue_position(clean));
        }
    }
    None
}

/// Whether the world `id` is the dimension written as `text`
/// (`minecraft:overworld`, or without the namespace).
fn same_dimension(id: &azalea::registry::identifier::Identifier, text: &str) -> bool {
    let (namespace, path) = text.split_once(':').unwrap_or(("minecraft", text));
    id.namespace() == namespace && id.path() == path
}

/// The listener's server list text: name, online time, queue (as
/// `attach.server_list` words it).
fn update_server_list(bot: &Client, state: &State, inner: &mut Inner) {
    let (Some(handle), Some(cfg)) = (&state.attach, &state.cfg().attach) else {
        return;
    };
    let phase = inner.session.phase(std::time::Instant::now());
    let pilot = handle.attached().map(|a| a.name);
    // called every second: only a MOTD that reads differently is written,
    // and the check allocates nothing unless the bot has no name yet
    let fallback;
    let name = match inner.username.as_deref() {
        Some(n) => n,
        None => {
            fallback = bot.username();
            &fallback
        }
    };
    let shown = phase.shown();
    if let Some((s, n, p)) = &inner.motd
        && *s == shown
        && n == name
        && *p == pilot
    {
        return;
    }
    handle.set_motd(Some(cfg.server_list.motd(&phase, name, pilot.as_deref())));
    inner.motd = Some((shown, name.to_owned(), pilot));
}

/// Set the listener's icon if it isn't set yet: at the first spawn, then
/// once a second until the bot's skin is in the tab list (see
/// [`IconRequest`]).
fn try_icon(bot: &Client, state: &State, inner: &mut Inner) {
    if let Some(last_try) = inner.icon.next() {
        inner.icon.done = request_icon(bot, state, last_try);
    }
}

/// Set the listener's icon: the bot's face from its skin (fetched from
/// Mojang's texture server) or a PNG file. False if the skin isn't known
/// yet and this isn't the `last_try`: then Steve's face is taken.
fn request_icon(bot: &Client, state: &State, last_try: bool) -> bool {
    let (Some(handle), Some(cfg)) = (state.attach.clone(), &state.cfg().attach) else {
        return true;
    };
    match cfg.server_list.icon.as_str() {
        "none" => {}
        "head" => {
            // the UUID first: reading it under the tab list's guard would
            // take the ECS lock twice
            let my_uuid = bot.uuid();
            let textures = bot
                .component::<azalea::local_player::TabList>()
                .ok()
                .and_then(|t| {
                    let me = t.get(&my_uuid)?;
                    Some(me.profile.properties.map.get("textures")?.value.clone())
                });
            if textures.is_none() && !last_try {
                return false;
            }
            let url = textures.as_deref().and_then(server_list::skin_url);
            tokio::spawn(async move {
                handle.set_favicon(Some(server_list::head_icon(url).await));
            });
        }
        path => match server_list::icon_from_file(path) {
            Ok(icon) => handle.set_favicon(Some(icon)),
            Err(e) => println!("server list icon: {e}"),
        },
    }
    true
}

/// Handle the packets of [`packets::PacketTap`], one after the other in
/// the order they came, on a task of their own (started once: the receiver
/// is taken).
fn start_packets(bot: &Client, state: &State) {
    let Some(mut packets) = state.packets.lock().take() else {
        return;
    };
    let (bot, state) = (bot.clone(), state.clone());
    tokio::spawn(async move {
        while let Some(packet) = packets.recv().await {
            on_packet(&bot, &state, &packet);
        }
    });
}

/// How often the watchdog looks.
const WATCHDOG_EVERY: Duration = Duration::from_secs(5);

/// Whether a connection that has been silent for `idle` is dead: only one in
/// the game counts (logging in has its own timeouts), and the server sends
/// keepalives every 15 s or so, also in a queue.
fn connection_dead(online: bool, idle: Duration) -> bool {
    online && idle >= packets::PACKET_SILENCE
}

fn push_console(inner: &mut Inner, text: String) {
    inner.chat_seq += 1;
    let seq = inner.chat_seq;
    inner.chat_log.push_back((seq, unix_now(), text));
    if inner.chat_log.len() > CHAT_LOG_LINES {
        inner.chat_log.pop_front();
    }
}

/// Leave a connection that went quiet or stalled during login/config, and
/// kick off a reconnect if the bot is ever left offline with no timer.
fn start_watchdog(bot: &Client, state: &State) {
    let (bot, state) = (bot.clone(), state.clone());
    tokio::spawn(async move {
        let mut every = tokio::time::interval(WATCHDOG_EVERY);
        let mut zombie_ticks = 0u32;
        let mut silent_tries = 0u32;
        loop {
            every.tick().await;
            let online = state.inner.lock().online_since.is_some();
            let health = life::connection_health(&bot);
            let idle = state.clock.idle_at(std::time::Instant::now());
            let action = life::watchdog_action(health, online, idle, &mut zombie_ticks);
            if life::stuck(action, health, &mut silent_tries) {
                // disconnect never took: the client is wedged, let systemd start a fresh one
                println!("still no packets after {} reconnect tries: restarting", life::STUCK_TRIES);
                push_console(&mut state.inner.lock(), "[pp] connection stuck: restarting".to_owned());
                tokio::time::sleep(Duration::from_millis(300)).await;
                std::process::exit(1);
            }
            match action {
                life::WatchdogAction::None => {}
                life::WatchdogAction::Disconnect(why) => {
                    println!("{why} ({}s): reconnecting", idle.as_secs());
                    {
                        let mut inner = state.inner.lock();
                        inner.watchdog_reason = Some(why.to_owned());
                        push_console(&mut inner, format!("[pp] {why}: reconnecting"));
                    }
                    // one try per silence: the disconnect takes a moment
                    state.clock.touch();
                    bot.disconnect();
                }
                life::WatchdogAction::ReconnectNow => {
                    let base = state.cfg().auto_reconnect.base();
                    if life::resume_reconnect(&bot, base) {
                        println!("offline with no rejoin scheduled: reconnecting");
                        push_console(
                            &mut state.inner.lock(),
                            "[pp] offline with no rejoin scheduled: reconnecting".to_owned(),
                        );
                        state.clock.touch();
                    }
                }
            }
        }
    });
}

/// The UUID of the player with this entity id, if we can see them.
fn player_uuid(bot: &Client, id: i32) -> Option<Uuid> {
    let entity = bot.entity_by_minecraft_id(MinecraftEntityId(id)).ok()??;
    (entity.kind().ok()? == EntityKind::Player).then(|| entity.uuid().ok())?
}

fn on_packet(bot: &Client, state: &State, packet: &ClientboundGamePacket) {
    let new_world = match packet {
        ClientboundGamePacket::Login(_)
        | ClientboundGamePacket::Respawn(_)
        | ClientboundGamePacket::SetTime(_) => state.server.lock().on_packet(packet),
        ClientboundGamePacket::BlockChangedAck(_)
        | ClientboundGamePacket::BlockUpdate(_)
        | ClientboundGamePacket::SectionBlocksUpdate(_)
        | ClientboundGamePacket::RemoveEntities(_) => {
            state.watching.load(Ordering::Relaxed) && state.server.lock().on_packet(packet)
        }
        _ => false,
    };
    let is_tab = matches!(packet, ClientboundGamePacket::TabList(_));
    let text_event = match packet {
        ClientboundGamePacket::TabList(p) => Some(format!("{}\n{}", p.header, p.footer)),
        ClientboundGamePacket::SetActionBarText(p) => Some(p.text.to_string()),
        _ => None,
    }
    .and_then(|s| {
        let pos = server_list::queue_position(&s);
        (pos.is_some() || s.contains("Connected to the server")).then_some((s, pos))
    });
    // a tab list that says nothing of a queue: the server's own
    let plain_tab = is_tab && text_event.is_none();
    let pearls = matches!(packet, ClientboundGamePacket::RemoveEntities(_))
        || matches!(packet, ClientboundGamePacket::AddEntity(p)
            if p.entity_type == EntityKind::EnderPearl);
    let player_add = matches!(packet, ClientboundGamePacket::AddEntity(p) if p.entity_type == EntityKind::Player);
    let thunder = match packet {
        ClientboundGamePacket::GameEvent(p) => autolog::thunder_event(p.event, p.param),
        _ => None,
    };
    let health = matches!(packet, ClientboundGamePacket::SetHealth(_));
    let own_pop = matches!(packet, ClientboundGamePacket::EntityEvent(p)
        if p.event_id == autolog::TOTEM_EVENT
            && bot.minecraft_id().is_ok_and(|id| id == p.entity_id));
    // most packets need nothing from the bot's state
    if !new_world
        && !pearls
        && !player_add
        && !plain_tab
        && text_event.is_none()
        && thunder.is_none()
        && !health
        && !own_pop
    {
        return;
    }
    let mut inner = state.inner.lock();
    if let Some((text, pos)) = text_event {
        let now = std::time::Instant::now();
        if is_tab {
            inner.session.on_tab_text(&text, now, pos);
        } else {
            inner.session.on_text_with(&text, now, pos);
        }
    }
    if plain_tab {
        inner.session.plain_tab();
    }
    let tick = inner.tick;
    if new_world {
        inner.tracker.clear();
        inner.registry.clear_removals();
        state.pearls.set_live(false);
        inner.forget_players();
        inner.session.leave_queue();
        inner.game_since = None;
        inner.world_gen = state.texts.world_gen();
        state.texts.set_quiet(false);
        state.players.set_live(false);
        inner.world_since = tick;
        inner.autolog.new_world();
        inner.death = Default::default();
        // the client dropped every entity with the old world
        inner.overlay.new_view();
    }
    if let Some(on) = thunder {
        inner.autolog.thundering = on;
    }
    if health {
        inner.autolog.health_known = true;
    }
    if own_pop {
        inner.autolog.popped(tick);
    }
    match packet {
        ClientboundGamePacket::AddEntity(p) if p.entity_type == EntityKind::EnderPearl => {
            if let Some(c) = inner.registry.pearl_back(p.uuid) {
                let (owner, trapdoor) = (c.owner, c.trapdoor);
                println!(
                    "the pearl of {owner}{} is back (it wasn't used): chamber kept",
                    config::at(trapdoor)
                );
                state.hooks.send(Hook::ChamberAdded {
                    owner,
                    owner_name: pull::name_of(bot, owner),
                    trapdoor,
                });
            }
            let known = inner
                .registry
                .chambers
                .iter()
                .find(|c| c.pearl_uuid == p.uuid)
                .map(|c| c.owner);
            if let Some(owner) = known {
                println!("pearl {} of {owner} seen again (id {})", p.uuid, p.id.0);
            }
            if !inner
                .tracker
                .add(p.id.0, p.uuid, p.data, known, tick, |id| {
                    player_uuid(bot, id)
                })
            {
                println!("tracking too many pearls, ignoring {}", p.uuid);
            }
            inner.registry.pearl_seen(p.uuid);
            state.pearls.finish_add(!inner.tracker.is_empty());
        }
        ClientboundGamePacket::AddEntity(p) if p.entity_type == EntityKind::Player => {
            on_player_added(bot, state, &mut inner, p);
        }
        ClientboundGamePacket::RemoveEntities(p) => {
            on_players_removed(state, &mut inner, &p.entity_ids);
            if inner.tracker.is_empty() {
                return;
            }
            // read once, and only if a pearl we track is among them (most
            // removals are mobs and items)
            let mut me = None;
            let mut removed_any = false;
            for id in &p.entity_ids {
                if let Some(pearl) = inner.tracker.remove(id.0) {
                    removed_any = true;
                    let me = *me.get_or_insert_with(|| bot.position().ok());
                    if let Some(c) = inner
                        .registry
                        .chambers
                        .iter()
                        .find(|c| c.pearl_uuid == pearl.uuid)
                    {
                        let dist = me.map(|m| m.distance_to(c.trapdoor.center()));
                        let near_tag = if dist.is_some_and(|d| d <= NEAR_DISTANCE) {
                            "near"
                        } else {
                            "far"
                        };
                        println!(
                            "pearl {} of {}{} removed (id {}, dist {}, {})",
                            pearl.uuid,
                            c.owner,
                            config::at(c.trapdoor),
                            id.0,
                            dist.map_or_else(|| "?".to_owned(), |d| format!("{d:.1}")),
                            near_tag,
                        );
                    }
                    let near = |c: &Chamber| {
                        me.is_some_and(|me| me.distance_to(c.trapdoor.center()) <= NEAR_DISTANCE)
                    };
                    inner.registry.pearl_removed(pearl.uuid, tick, near);
                }
            }
            if removed_any {
                state.pearls.set_live(!inner.tracker.is_empty());
            }
        }
        _ => {}
    }
}

/// A player entity appeared: an enter, if alerts are on and it counts.
/// One the tab list doesn't name yet is tried again for a moment.
fn on_player_added(bot: &Client, state: &State, inner: &mut Inner, p: &ClientboundAddEntity) {
    inner.pending_players.retain(|q| q.seen.uuid != p.uuid);
    let seen = Seen {
        id: p.id.0,
        uuid: p.uuid,
        position: BlockPos::from(p.position),
    };
    match pull::name_of(bot, p.uuid) {
        Some(name) => admit(bot, state, inner, &seen, &name),
        None if inner.pending_players.len() < MAX_PENDING_PLAYERS
            && p.uuid != bot.uuid()
            && state.cfg().tracks_players()
            && inner.in_game() =>
        {
            inner.pending_players.push(PendingPlayer {
                seen,
                since: std::time::Instant::now(),
            });
        }
        None => {}
    }
    state.players.finish_add(inner.players_live());
    autolog::scan_players(bot, state, inner);
}

/// A player named by the tab list: tracked and, if it counts, told.
/// Nothing in the queue (or while offline): those players aren't the
/// base's.
fn admit(bot: &Client, state: &State, inner: &mut Inner, seen: &Seen, name: &str) {
    let cfg = state.cfg();
    let vr = &cfg.visual_range;
    if !cfg.tracks_players() || seen.uuid == bot.uuid() || !inner.in_game() {
        return;
    }
    let ignored = ignored(&cfg, inner, seen.uuid, name);
    let alert = inner.visual.add(
        (seen.id, seen.uuid, name),
        ignored,
        vr,
        std::time::Instant::now(),
    );
    if let Some(visual::Alert::Entered(uuid, name)) = alert {
        println!("{name} ({uuid}) entered visual range");
        notify_pilot(state, &format!("§b[pp] §f{name} §7entered visual range"));
        state.hooks.send(Hook::PlayerEntered {
            player: name,
            uuid,
            position: seen.position,
        });
    }
}

/// Whether no alert is told about this player. With alerts off the player
/// is only tracked, for the autolog.
fn ignored(cfg: &Config, inner: &Inner, uuid: Uuid, name: &str) -> bool {
    let vr = &cfg.visual_range;
    !vr.enabled
        || visual::listed(&cfg.ignore, uuid, name)
        || visual::listed(&cfg.friends, uuid, name)
        || (vr.ignore_chamber_owners && inner.pulls(uuid))
}

/// The players loaded now, as entity id and UUID.
fn loaded_players(bot: &Client) -> Vec<(i32, Uuid)> {
    use azalea::{
        ecs::prelude::{With, Without},
        entity::{EntityUuid, LocalEntity, metadata::Player},
    };
    let mut ecs = bot.ecs.write();
    let mut query = ecs
        .query_filtered::<(&MinecraftEntityId, &EntityUuid), (With<Player>, Without<LocalEntity>)>(
        );
    query.iter(&ecs).map(|(id, uuid)| (id.0, **uuid)).collect()
}

/// Tracking players began (alerts switched on): those already in view are
/// listed, told when they leave, and no enter is told.
fn seed_players(bot: &Client, state: &State, inner: &mut Inner) {
    let cfg = state.cfg();
    if !cfg.tracks_players() || !inner.in_game() {
        return;
    }
    let now = std::time::Instant::now();
    for (id, uuid) in loaded_players(bot) {
        let Some(name) = pull::name_of(bot, uuid).filter(|_| uuid != bot.uuid()) else {
            continue;
        };
        let ignored = ignored(&cfg, inner, uuid, &name);
        inner.visual.seed((id, uuid, &name), ignored, now);
    }
    state.players.set_live(inner.players_live());
    autolog::scan_players(bot, state, inner);
}

/// The players waiting for the tab list: those it names now are admitted,
/// those it never names are dropped.
fn retry_players(bot: &Client, state: &State, inner: &mut Inner) {
    if inner.pending_players.is_empty() {
        return;
    }
    let named = inner.take_named(std::time::Instant::now(), |u| pull::name_of(bot, u));
    for (seen, name) in named {
        admit(bot, state, inner, &seen, &name);
    }
    state.players.set_live(inner.players_live());
    autolog::scan_players(bot, state, inner);
}

/// Entities were removed: the players among them left.
fn on_players_removed(state: &State, inner: &mut Inner, ids: &[MinecraftEntityId]) {
    let before = inner.pending_players.len();
    inner
        .pending_players
        .retain(|p| !ids.iter().any(|id| id.0 == p.seen.id));
    if inner.visual.is_empty() {
        if inner.pending_players.len() != before {
            state.players.set_live(inner.players_live());
        }
        return;
    }
    let cfg = state.cfg();
    for id in ids {
        let alert = inner.visual.remove(id.0, &cfg.visual_range);
        // tracked for the autolog only, with alerts off: no leave told
        if let Some(visual::Alert::Left(uuid, name)) = alert.filter(|_| cfg.visual_range.enabled) {
            println!("{name} ({uuid}) left visual range");
            notify_pilot(state, &format!("§b[pp] §f{name} §7left visual range"));
            state.hooks.send(Hook::PlayerLeft { player: name, uuid });
        }
    }
    state.players.set_live(inner.players_live());
}

/// Once a second: stalked players, the queue, the session limit and the
/// tasks that are due.
fn watch_tick(bot: &Client, state: &State, inner: &mut crate::Guard<'_>) {
    let cfg = state.cfg();
    let now = std::time::Instant::now();
    let phase = inner.session.phase(now);
    if inner.session.in_game(now) {
        inner.game_since.get_or_insert(now);
    } else {
        inner.game_since = None;
    }
    state.texts.set_quiet_if(
        packets::texts_quiet(
            inner.game_since,
            now,
            cfg.reads_queue_in_game(),
            inner.session.had_queue(),
        ),
        inner.world_gen,
    );
    let (queue, online) = match phase {
        server_list::Phase::Queue { position, .. } => (Some(position), None),
        server_list::Phase::Game { online } => (None, Some(online)),
        server_list::Phase::Offline => (None, None),
    };
    if let Some(passed) = inner.queue_watch.step(&cfg.queue_warning, queue)
        && let Some(position) = queue
    {
        println!("queue position {position} (passed {passed})");
        notify_pilot(
            state,
            &format!("§b[pp] §fqueue position §e{position} §7(passed {passed})"),
        );
        state.hooks.send(Hook::QueueWarning {
            queue_position: position,
            threshold: passed,
        });
    }
    if online.is_none() || !inner.in_game() {
        return;
    }
    if cfg.stalk.is_empty() {
        inner.stalk.reset();
    } else {
        let me = bot.uuid();
        let sightings = match bot.component::<azalea::local_player::TabList>() {
            Ok(tab) => inner.stalk.step_iter(
                &cfg.stalk,
                tab.values()
                    .filter(|p| p.profile.uuid != me)
                    .map(|p| (p.profile.uuid, p.profile.name.as_str())),
                |u| *u != me && tab.contains_key(u),
            ),
            Err(_) => Vec::new(),
        };
        for s in sightings {
            let action = if s.joined { "joined" } else { "left" };
            println!("{} ({}) {action} the server", s.name, s.uuid);
            notify_pilot(state, &format!("§b[pp] §f{} §7{action} the server", s.name));
            state.hooks.send(Hook::Stalk {
                player: s.name,
                uuid: s.uuid,
                action,
            });
        }
    }
    if let Some(online) = online
        && let Some(left) =
            watch::session_due(&cfg.session_limit, online, &mut inner.session_warned)
    {
        println!("session time limit: {left} min left");
        notify_pilot(state, &format!("§c[pp] session time limit in §e{left} min"));
        state.hooks.send(Hook::SessionLimit { minutes_left: left });
    }
    if std::mem::take(&mut inner.connect_tasks) {
        ops::run_event(bot, state, inner, watch::TaskEvent::Connect);
    }
    let due = inner.sched.due(&cfg.tasks, now, unix_now());
    for task in &due.run {
        ops::run_task(bot, state, inner, task);
    }
    if !due.done.is_empty() {
        let rest: Vec<watch::Task> = state
            .cfg()
            .tasks
            .iter()
            .filter(|t| !due.done.contains(t))
            .cloned()
            .collect();
        if let Err(e) = settings::set_raw(
            state,
            inner,
            settings::TASKS,
            serde_json::to_value(rest).unwrap_or_default(),
        ) {
            eprintln!("can't drop a task that ran: {e}");
        }
    }
}

/// A line in the attached person's chat, if someone is attached.
fn notify_pilot(state: &State, line: &str) {
    if let Some(handle) = &state.attach
        && handle.attached().is_some()
    {
        handle.notice(line);
    }
}

fn sweep_chambers(bot: &Client, state: &State, inner: &mut Inner, tick: u64) {
    // everything from the bot (its ECS lock) first, the world's lock
    // last: holding the two the other way round can deadlock with the
    // ECS writer that takes the world's lock
    let eligible = tick >= inner.world_since + SWEEP_AFTER_WORLD_TICKS;
    // nothing on file in this world: nothing to sweep, no locks taken
    let dimension = eligible
        .then(|| {
            // compared in place: the name is only copied when needed
            let world = bot.component::<azalea::world::WorldName>().ok()?;
            inner
                .registry
                .chambers
                .iter()
                .any(|c| same_dimension(&world.0, c.dimension()))
                .then(|| world.to_string())
        })
        .flatten();
    let mut pending_owners: Vec<Uuid> = Vec::new();
    if let Some(dim) = dimension.as_deref() {
        for c in &inner.registry.chambers {
            if c.removed_at.is_some()
                && c.dimension() == dim
                && !pending_owners.contains(&c.owner)
            {
                pending_owners.push(c.owner);
            }
        }
    }
    let online_owners: Vec<Uuid> =
        if !pending_owners.is_empty() || !state.cfg().api.users.is_empty() {
            bot.component::<azalea::local_player::TabList>()
                .map(|tab| {
                    remember_names(&mut inner.known_names, &state.cfg().api.users, |u| {
                        tab.get(&u).map(|e| e.profile.name.as_str())
                    });
                    pending_owners
                        .into_iter()
                        .filter(|u| tab.contains_key(u))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
    let forgotten = match &dimension {
        Some(dim) => {
            let owner_online = |u: Uuid| online_owners.contains(&u);
            let world = bot.world().ok();
            // one read lock for the whole sweep, nothing from the bot
            // under it
            let world = world.as_ref().map(|w| w.read());
            let trapdoor_ok = |pos: BlockPos| {
                let state = world.as_ref()?.get_block_state(pos)?;
                Some(is_pull_trapdoor(BlockKind::from(state)))
            };
            // the running job reports its own chamber (and only that
            // one: the owner's other chambers are swept as usual)
            let running = inner.running_job.as_ref().map(|j| j.trapdoor);
            inner
                .registry
                .sweep(tick, (dim, running), trapdoor_ok, owner_online)
        }
        None => Vec::new(),
    };
    for c in forgotten {
        let why = if c.removed_at.is_some() {
            "pearl_gone"
        } else {
            "trapdoor_gone"
        };
        println!(
            "forgot chamber{} (owner {}, pearl {}, why {why})",
            config::at(c.trapdoor),
            c.owner,
            c.pearl_uuid
        );
        if why == "pearl_gone" && state.whitelist.read().allows(c.owner) {
            remind_pearl_gone(bot, state, inner, &c);
        }
        state.hooks.send(Hook::ChamberForgotten {
            owner: c.owner,
            trapdoor: c.trapdoor,
            label: c.label,
            why,
        });
    }
}

fn on_tick(bot: &Client, state: &State) {
    // written after the lock is let go: the API waits on it meanwhile. Declared
    // before the lock so that, if this panics, the lock is let go before the
    // guard takes it.
    let mut save: Option<(registry::Save, SaveGuard)> = None;
    let mut inner = state.inner.lock();
    inner.tick += 1;
    let tick = inner.tick;
    inner
        .tracker
        .resolve_owners(tick, |id| player_uuid(bot, id));
    for (id, pearl_uuid) in inner.tracker.take_settled(tick) {
        settle(bot, state, &mut inner, id, pearl_uuid);
    }
    if tick.is_multiple_of(20) {
        // armed pulls and standbys that ran out in line end now, not when
        // the bot gets to them
        let expired = inner.queue.take_expired(std::time::Instant::now());
        if !expired.is_empty() {
            let attached = attach_active(bot, state);
            for job in expired {
                let standby = job.hold.as_ref().is_some_and(|h| h.get().standby);
                let outcome = Outcome::Failed(pull::Reason::ran_out(standby));
                println!("pull for {}: {outcome:?} (queued)", job.player);
                let dimension = bot.world_name().ok().map(|w| w.to_string());
                finish(
                    bot,
                    state,
                    &mut inner,
                    attached,
                    &job,
                    (outcome, true),
                    dimension.as_deref(),
                );
            }
        }
        update_server_list(bot, state, &mut inner);
        try_icon(bot, state, &mut inner);
        sweep_chambers(bot, state, &mut inner, tick);
    }

    let active = attach_active(bot, state);
    if active != std::mem::replace(&mut inner.was_attached, active) {
        if active {
            println!("a client attached: pulls pause");
            let who = state.attach.as_ref().and_then(AttachHandle::attached);
            state.hooks.send(Hook::Attached {
                player: who.as_ref().map_or_else(String::new, |w| w.name.clone()),
                uuid: who.map_or(Uuid::nil(), |w| w.uuid),
            });
        } else {
            println!("the client detached: pulls resume");
            state.hooks.send(Hook::Detached);
        }
    }
    // the crouch ends whatever else the bot is doing, and before it walks
    let stand = active || inner.busy;
    if inner.afk.release(tick, stand) {
        let _ = bot.set_crouching(false);
    }
    let redraw = tick.is_multiple_of(pilot::REDRAW_TICKS);
    if redraw {
        pilot::remember_trapdoors(&mut inner);
    }
    pilot::tick(bot, state, &mut inner, redraw);
    // after the queue: the players are the base's then
    if inner.reseed && inner.in_game() {
        inner.reseed = false;
        seed_players(bot, state, &mut inner);
    }
    retry_players(bot, state, &mut inner);
    if tick.is_multiple_of(20) {
        watch_tick(bot, state, &mut inner);
    }
    life::tick(bot, state, &mut inner);
    autolog::tick(bot, state, &mut inner, tick);
    if let Some(msg) = inner.outbox.release(active, tick) {
        bot.chat(msg);
    }
    // before the idle tick: auto-kill leaves the held slot alone while a
    // totem swap is under way
    let leaving = inner.autolog.pending.is_some();
    let cfg = state.cfg();
    // with a health rule the check is every tick (a burst of damage can't
    // wait half a second); it is a component read until health is low
    let looks =
        inner.totem.swapping() || cfg.totem.health > 0 || tick.is_multiple_of(TOTEM_CHECK_TICKS);
    // a dead bot does nothing on the death screen; the placeholder health
    // before the first reading is no reading; armor being put on is not
    // interrupted by a click
    let dead = life::is_dead(bot, &inner);
    let known = inner.autolog.health_known;
    let settling = tick < inner.armor_next;
    if cfg.auto_totem
        && !dead
        && !active
        && !leaving
        && looks
        && (inner.totem.swapping()
            || (!settling
                && (cfg.totem.health == 0
                    || (known
                        && idle::totem_wanted(cfg.totem.health, bot.health().unwrap_or(20.0))))))
        && !state.hands.taken()
    {
        // a click in the inventory only while the bot stands idle
        let may_click = !inner.busy && act::stationary(bot);
        idle::equip_totem(bot, &mut inner.totem, tick, may_click);
    }
    let job = if dead { None } else { inner.next_job(active) };
    if let Some(job) = job {
        inner.busy = true;
        inner.running_job = Some(job.clone());
        tokio::spawn(run_job(bot.clone(), state.clone(), job));
    } else if !dead && !inner.busy && !active && !leaving && inner.queue.is_empty() {
        idle_tick(bot, state, &cfg, &mut inner, tick);
    }

    // one write at a time: a slow one isn't overtaken by the next
    if tick.is_multiple_of(20) && !inner.saving {
        let taken = inner.registry.take_save().unwrap_or_else(|e| {
            eprintln!("couldn't save chambers: {e}");
            None
        });
        if let Some(taken) = taken {
            inner.saving = true;
            save = Some((taken, SaveGuard::new(state.inner.clone())));
        }
    }

    drop(inner);
    if let Some((save, guard)) = save {
        // the write syncs to disk: not on the event task
        tokio::task::spawn_blocking(move || run_save(guard, || save.write()));
    }
}

/// Zero-alloc lookup of `inner.home` if the bot is currently in its dimension.
fn home_here(bot: &Client, inner: &Inner) -> Option<config::HomePos> {
    let home = inner.home.as_ref()?;
    let world = bot.component::<azalea::world::WorldName>().ok()?;
    same_dimension(&world.0, &home.dimension).then_some(home.pos)
}

/// One tick with nothing queued, running or attached: fight, eat, restock,
/// look around, keep from being kicked as AFK.
fn idle_tick(bot: &Client, state: &State, cfg: &Config, inner: &mut Inner, tick: u64) {
    if inner.auto_kill.enabled {
        // the nearest-entity search is a full scan: 5 times a second is
        // plenty. A mob aimed at is followed up every tick. No new mob
        // (and no weapon change) while auto-totem holds a slot for its swap.
        let scan = tick.is_multiple_of(4);
        if !inner.totem.swapping() && (scan || inner.attack.aiming()) {
            // the attack state is taken out so the check can read the rest
            let mut attack = std::mem::take(&mut inner.attack);
            let shared: &Inner = inner;
            let fighting = idle::attack_nearest(
                bot,
                &shared.auto_kill,
                &mut attack,
                (tick, scan, act::stationary(bot)),
                state.server.lock().tps(),
                &|uuid, name| !protects(shared, cfg, uuid, name),
            );
            inner.attack = attack;
            if fighting {
                return;
            }
        }
    }
    let now = std::time::Instant::now();
    if cfg.anti_afk.enabled && cfg.anti_afk.swing && inner.next_swing.is_none_or(|t| now >= t) {
        let every = Duration::from_secs(cfg.anti_afk.every_s);
        inner.next_swing = Some(idle::next_swing(now, every, rand::random()));
        act::swing(bot);
    }
    let afk = inner.afk.due(&cfg.anti_afk, tick, rand::random);
    if afk.unsneak {
        let _ = bot.set_crouching(false);
    }
    if afk.rotate {
        let yaw = rand::random::<f32>() * 360.0 - 180.0;
        let pitch = rand::random::<f32>() * 60.0 - 30.0;
        let _ = bot.set_direction(yaw, pitch);
    }
    if afk.jump && idle::may_jump(cfg.anti_afk.only_in_liquid, idle::in_liquid(bot)) {
        bot.jump();
    }
    if afk.sneak {
        let _ = bot.set_crouching(true);
    }
    if afk.walk && act::stationary(bot) && afk_walk(bot, state, inner) {
        return;
    }
    if cfg.auto_armor
        && tick.is_multiple_of(20)
        && tick >= inner.armor_next
        && !inner.totem.swapping()
        && !state.hands.taken()
        && act::stationary(bot)
        && idle::equip_armor(bot)
    {
        // nothing else clicks or takes the hotbar until it has settled
        inner.armor_next = tick + idle::ARMOR_SETTLE_TICKS;
        return;
    }
    if cfg.auto_look.enabled && tick.is_multiple_of(10) {
        idle::look_at_player(bot, cfg.auto_look.range);
    }
    // pushed or knocked away from home while idle: walk back (once a minute)
    if tick.is_multiple_of(DRIFT_CHECK_TICKS)
        && let Ok(here) = bot.position()
        && let Some(home) = home_here(bot, inner)
    {
        let away = here.distance_to(home.vec3());
        if away > HOME_DRIFT_EPS && away <= f64::from(HOME_MAX) {
            println!("{away:.1} blocks from home{}: walking back", config::at(home));
            inner.busy = true;
            tokio::spawn(walk_home_idle(bot.clone(), state.clone(), home));
            return;
        }
    }
    if tick.is_multiple_of(20) && tick >= inner.armor_next {
        let now = std::time::Instant::now();
        let need = if inner.autolog.health_known && inner.next_eat.is_none_or(|t| now >= t) {
            supplies::eat_need(bot, &cfg.supplies)
        } else {
            supplies::Need::No
        };
        if let supplies::Need::NoFood(food) = need {
            warn_no_food(state, inner, food);
        }
        if need == supplies::Need::Food {
            inner.busy = true;
            tokio::spawn(eat(bot.clone(), state.clone()));
        } else if inner.next_restock.is_none_or(|t| now >= t)
            && supplies::wants_restock(bot, &cfg.supplies, cfg.drop_pearls)
        {
            // the wait before the next trip is set when this one ends
            inner.busy = true;
            tokio::spawn(restock(bot.clone(), state.clone()));
        }
    }
}

/// How long between two "out of food" warnings (10 minutes).
const FOOD_WARNING_EVERY: Duration = Duration::from_secs(600);

/// Tell the admin the bot should eat and has nothing it may eat, if
/// `supplies.eat_warning` is on: the log, an attached pilot and the
/// webhooks. Not more than once in [`FOOD_WARNING_EVERY`].
fn warn_no_food(state: &State, inner: &mut Inner, food: u32) {
    if !state.cfg().supplies.eat_warning {
        return;
    }
    let now = std::time::Instant::now();
    if inner.next_food_warning.is_some_and(|t| now < t) {
        return;
    }
    inner.next_food_warning = Some(now + FOOD_WARNING_EVERY);
    println!("out of food (food level {food})");
    notify_pilot(state, &format!("§c[pp] out of food §7(food level {food})"));
    state.hooks.send(Hook::NoFood { food });
}

/// Whether auto-kill must leave this player alone: a friend, one ignored,
/// an owner or anyone who may attach or pull, one being pulled or just
/// pulled, or whitelisted.
fn protects(inner: &Inner, cfg: &Config, uuid: Uuid, name: &str) -> bool {
    visual::listed(&cfg.ignore, uuid, name)
        || visual::listed(&cfg.friends, uuid, name)
        || cfg.whitelist.contains(&uuid)
        || inner.attach_allow.contains(&uuid)
        || inner.spectator_allow.contains(&uuid)
        || owner::is_owner(&inner.station, cfg, &inner.attach_allow, uuid)
        || inner.pulls(uuid)
        || inner.visual.is_puller(uuid)
        || inner.queue.jobs().any(|j| j.uuid == uuid)
}

/// Step from home and back, as an anti-AFK action: false if nothing is
/// started (no home, too far from it, no safe spot).
fn afk_walk(bot: &Client, state: &State, inner: &mut Inner) -> bool {
    let Some(home) = home_here(bot, inner) else {
        return false;
    };
    let Ok(here) = bot.position() else {
        return false;
    };
    if here.distance_to(home.vec3()) > idle::WALK_RADIUS + 0.5 {
        return false;
    }
    let Ok(world) = bot.world() else {
        return false;
    };
    let target = {
        let world = world.read();
        idle::walk_target(home.block_pos(), BlockPos::from(here), rand::random(), |p| {
            idle::standable_in_world(&world, p)
        })
    };
    let Some(target) = target else {
        return false;
    };
    inner.busy = true;
    tokio::spawn(afk_walk_task(bot.clone(), state.clone(), home, target));
    true
}

/// The walk to `target` and back to `home`, cut short by an attach or a
/// pull.
async fn afk_walk_task(bot: Client, state: State, home: config::HomePos, target: BlockPos) {
    let _busy = BusyGuard(state.inner.clone());
    let deadline = Instant::now() + AFK_WALK_DEADLINE;
    let walk = async {
        let there = walk_straight(&bot, target.center(), home.y(), deadline).await;
        bot.wait_ticks(10).await;
        let back = walk_straight(&bot, home.block_pos().center(), home.y(), deadline).await
            && pull::align_to_pos(&bot, home.vec3(), deadline).await;
        there && back
    };
    if walk_home_stoppable(&bot, &state, walk).await == Home::Failed {
        // a failed step leaves the bot where it is: the drift check brings
        // it home
        println!("anti-AFK walk to{} failed", config::at(target));
    }
}

/// Stops the bot walking when dropped (the walk was cut short).
struct StopWalk(Client);

impl Drop for StopWalk {
    fn drop(&mut self) {
        self.0.walk(azalea::WalkDirection::None);
    }
}

/// Walk in a straight line to `goal`, which is checked flat and solid: no
/// pathfinder, so no detour off the floor. Gives up if the bot leaves level
/// `y` (within [`pull::HOME_Y_EPS`]) or the time is up.
async fn walk_straight(bot: &Client, goal: azalea::Vec3, y: f64, deadline: Instant) -> bool {
    let _stop = StopWalk(bot.clone());
    loop {
        let Ok(pos) = bot.position() else {
            return false;
        };
        if Instant::now() >= deadline || (pos.y - y).abs() > pull::HOME_Y_EPS {
            return false;
        }
        let (dx, dz) = (goal.x - pos.x, goal.z - pos.z);
        if dx * dx + dz * dz <= AFK_WALK_NEAR * AFK_WALK_NEAR {
            return true;
        }
        if let Ok(eye) = bot.eye_position() {
            bot.look_at(azalea::Vec3::new(goal.x, eye.y, goal.z));
        }
        bot.walk(azalea::WalkDirection::Forward);
        bot.wait_ticks(1).await;
    }
}

/// The longest an anti-AFK step may take, there and back.
const AFK_WALK_DEADLINE: Duration = Duration::from_secs(15);
/// How near a target counts as reaching it during an anti-AFK walk.
const AFK_WALK_NEAR: f64 = 0.25;
/// Distance from home before the idle drift check walks the bot back.
const HOME_DRIFT_EPS: f64 = 0.25;

/// Ticks between two looks at the offhand for auto-totem (half a second).
const TOTEM_CHECK_TICKS: u64 = 10;

/// Ticks between two checks that the idle bot is still at home (1 minute).
const DRIFT_CHECK_TICKS: u64 = 1200;

/// The walk back home after drifting, cut short by an attach or a pull.
async fn walk_home_idle(bot: Client, state: State, home: config::HomePos) {
    let _busy = BusyGuard(state.inner.clone());
    let walk = pull::goto_home(&bot, home, Instant::now() + JOB_DEADLINE);
    match walk_home_stoppable(&bot, &state, walk).await {
        Home::Failed => println!("couldn't get back home{}", config::at(home)),
        Home::Arrived | Home::NewJob | Home::Attached => {}
    }
}

async fn eat(bot: Client, state: State) {
    let _busy = BusyGuard(state.inner.clone());
    // the held slot is the food's until the meal is over
    let _hands = state.hands.take();
    // an attach or a pull that comes in ends it
    let stop = stop_on_attach_or_job(bot.clone(), state.clone());
    let cfg = state.cfg();
    let ate = pull::before_attach(supplies::eat(&bot, &cfg.supplies), stop);
    let ate = ate.await;
    let mut inner = state.inner.lock();
    match ate {
        Some(false) => {
            let wait = retry_wait(EAT_WAIT, inner.eat_fails, EAT_WAIT_MAX);
            inner.eat_fails = inner.eat_fails.saturating_add(1);
            inner.next_eat = Some(std::time::Instant::now() + wait);
            println!(
                "tried to eat, but the food bar didn't go up: not again for {}s",
                wait.as_secs()
            );
        }
        Some(true) => {
            inner.eat_fails = 0;
            inner.next_eat = None;
        }
        None => {}
    }
}

/// A trip to the supply barrel and back home, cut short by an attach.
async fn restock(bot: Client, state: State) {
    let _busy = BusyGuard(state.inner.clone());
    let deadline = Instant::now() + JOB_DEADLINE;
    let cfg = state.cfg();
    let want_pearls = if cfg.drop_pearls > 0 {
        cfg.supplies.keep_pearls
    } else {
        0
    };
    settle_home_here(&bot, &state);
    let before = supplies::counts(&bot, &cfg.supplies);
    // Some(false): failed or nothing gained
    let trip = async {
        let got = supplies::restock(&bot, &cfg.supplies, want_pearls, cfg.reach, deadline).await;
        let gained = match got {
            Ok((pearls, food)) => {
                println!("restocked: {pearls} pearls, {food} food");
                pearls > before.0 || food > before.1
            }
            Err(why) => {
                println!("restock failed: {why}");
                false
            }
        };
        let dimension = bot.world_name().ok().map(|w| w.to_string());
        let home = state.inner.lock().home_in(dimension.as_deref());
        if let Some(home) = home
            && !pull::goto_home(&bot, home, deadline).await
        {
            println!("couldn't get back home{}", config::at(home));
        }
        gained
    };
    // a person attaching, or a pull asked for, ends the trip
    let stop = stop_on_attach_or_job(bot.clone(), state.clone());
    let gained = pull::before_attach(trip, stop).await;
    if gained.is_none() {
        bot.stop_pathfinding();
        println!("a client attached or a pull came in: restock stopped");
    }
    let every = Duration::from_secs(cfg.supplies.restock_every_s);
    let mut inner = state.inner.lock();
    let (fails, wait) = restock_backoff(gained, inner.restock_fails, every);
    inner.restock_fails = fails;
    inner.next_restock = Some(std::time::Instant::now() + wait);
}

/// A pearl has been around long enough: see if it's parked in a chamber.
fn settle(bot: &Client, state: &State, inner: &mut Inner, id: i32, pearl_uuid: Uuid) {
    let Some(pos) = bot
        .entity_by_uuid(pearl_uuid)
        .and_then(|e| e.position().ok())
    else {
        return;
    };
    let pos = BlockPos::from(pos);
    let Ok(world) = bot.world() else { return };
    let trapdoor = {
        let world = world.read();
        find_trapdoor(pos, |p| {
            world
                .get_block_state(p)
                .map_or(Cell::Solid, detect::column_cell)
        })
    };
    let Some(trapdoor) = trapdoor else { return };
    let dimension = bot.world_name().ok().map(|w| w.to_string());
    let dim = dimension.as_deref();
    inner.tracker.set_trapdoor(id, trapdoor);
    let owners = inner.tracker.owners_at(trapdoor);
    if owners == [detect::Owner::Unknown]
        && let Some(owner) = inner.registry.adopt(trapdoor, dim, pearl_uuid, pos)
    {
        inner.tracker.set_owner(id, owner);
        println!("found the imported pearl of {owner}{}", config::at(trapdoor));
        return;
    }
    match single_owner(&owners) {
        Some(owner)
            if !under_limit(
                &inner.registry,
                owner,
                (trapdoor, dim),
                state.cfg().pearl_limit,
            ) =>
        {
            println!(
                "{owner} is at the pearl limit: not saving the pearl{}",
                config::at(trapdoor)
            );
            // a pearl that isn't saved doesn't count at its trapdoor: it
            // would make the next pearl there one of "mixed owners"
            inner.tracker.ignore(id);
            let name = pull::name_of(bot, owner);
            if let Some(name) = name
                && state.whitelist.read().allows(owner)
            {
                let limit = state.cfg().pearl_limit;
                let text = messages::fill(
                    &state.cfg().chat.messages.limit_reached,
                    &[("limit", &limit)],
                );
                tell(bot, inner, attach_active(bot, state), &name, &text, false);
            }
        }
        Some(owner)
            if inner
                .registry
                .chambers
                .iter()
                .find(|c| c.is_at(trapdoor, dim))
                .is_some_and(|c| c.owner != owner && pull::name_of(bot, c.owner).is_none()) =>
        {
            // the chamber's owner is offline, so their pearl isn't loaded:
            // it is still theirs, and a pull would take both pearls
            println!(
                "a pearl of {owner} landed in an offline player's chamber{}: not saved",
                config::at(trapdoor)
            );
            inner.tracker.ignore(id);
        }
        Some(owner) => {
            let owner_name = pull::name_of(bot, owner);
            let new = inner.registry.upsert(Chamber {
                pos,
                trapdoor,
                owner,
                pearl_uuid,
                label: None,
                owner_name: owner_name.clone(),
                seen_at: unix_now(),
                dimension: dimension.clone(),
                removed_at: None,
            });
            if new {
                let allowed = state.whitelist.read().allows(owner);
                println!(
                    "a pearl of {} ({owner}, pearl {pearl_uuid}) is saved{}{}",
                    owner_name.as_deref().unwrap_or("?"),
                    config::at(trapdoor),
                    if allowed {
                        ""
                    } else {
                        ", but they aren't on the whitelist: no message, and the bot ignores them"
                    }
                );
                if let Some(name) = &owner_name
                    && allowed
                {
                    let message = &state.cfg().chat.messages.saved;
                    tell(bot, inner, attach_active(bot, state), name, message, false);
                }
                state.hooks.send(Hook::ChamberAdded {
                    owner,
                    owner_name,
                    trapdoor,
                });
            }
        }
        None if keeps_chamber(&inner.registry, trapdoor, dim, &owners) => {
            println!(
                "another pearl landed in the chamber{}: keeping its owner",
                config::at(trapdoor)
            );
        }
        None if owners == [detect::Owner::Unknown] => {
            if throttled_once(&format!("unknown thrower {trapdoor}")) {
                println!(
                    "a pearl{} has no known thrower (thrown before the bot saw \
                     the player, or by someone out of sight): not saved, throw a new one",
                    config::at(trapdoor)
                );
            }
        }
        None => {
            if let Some(c) = inner.registry.remove_trapdoor(trapdoor, dim) {
                println!(
                    "chamber{} has pearls with mixed or unknown owners, ignoring it",
                    config::at(trapdoor)
                );
                state.hooks.send(Hook::ChamberForgotten {
                    owner: c.owner,
                    trapdoor,
                    label: c.label,
                    why: "mixed_owners",
                });
            }
        }
    }
}

/// Whether a chamber on file at `trapdoor` stays although its pearls have
/// mixed owners: its owner's pearl is still there, so someone else's pearl
/// thrown in doesn't take it away.
fn keeps_chamber(
    registry: &Registry,
    trapdoor: BlockPos,
    dimension: Option<&str>,
    owners: &[detect::Owner],
) -> bool {
    registry
        .chambers
        .iter()
        .find(|c| c.is_at(trapdoor, dimension))
        .is_some_and(|c| owners.contains(&detect::Owner::Known(c.owner)))
}

/// The sender's UUID and tab-list name: the packet's own UUID when it has
/// one (it must be in the tab list), else the exact name. Not ignoring
/// case: a plugin nickname like "bob" must not pass for "Bob".
fn find_sender<'a>(
    sender: Option<Uuid>,
    name: &str,
    mut tab: impl Iterator<Item = (Uuid, &'a str)>,
) -> Option<(Uuid, String)> {
    let found = match sender {
        Some(u) => tab.find(|(t, _)| *t == u),
        None => tab.find(|(_, n)| *n == name),
    };
    found.map(|(u, n)| (u, n.to_owned()))
}

/// A line with no sender we could read that still looks like a whisper
/// with a command word in it: the server may use a whisper format we
/// don't know.
fn unknown_whisper(text: &str, words: &chat::Commands) -> bool {
    // most lines are neither: no copy of the text, nothing long
    if text.len() > CHAT_LINE_BYTES {
        return false;
    }
    // the bot's own whispers, echoed back
    let echo = ["[me ->", "-> ", "You whisper", "To "];
    if echo.iter().any(|e| text.starts_with(e)) {
        return false;
    }
    let marked = text.contains("->")
        || text.contains("From ")
        || text
            .as_bytes()
            .windows(7)
            .any(|w| w.eq_ignore_ascii_case(b"whisper"));
    marked && text.split_whitespace().any(|w| words.word(w).is_some())
}

/// Tell the owner their chamber's pearl went without a pull, and once more
/// after [`messages::PEARL_GONE_REMINDER`] unless a new pearl is saved there
/// meanwhile.
fn remind_pearl_gone(bot: &Client, state: &State, inner: &mut Inner, c: &Chamber) {
    let text = state.cfg().chat.messages.pearl_gone(c.label.as_deref());
    if text.is_empty() {
        return;
    }
    if let Some(name) = pull::name_of(bot, c.owner) {
        let attached = attach_active(bot, state);
        tell_prio(
            bot,
            inner,
            attached,
            (&name, &text, false),
            request::PRIO_NORMAL,
        );
    }
    let (bot, state, owner, trapdoor, dim) = (
        bot.clone(),
        state.clone(),
        c.owner,
        c.trapdoor,
        c.dimension().to_owned(),
    );
    let session = inner.session_id;
    tokio::spawn(async move {
        tokio::time::sleep(messages::PEARL_GONE_REMINDER).await;
        let Some(name) = pull::name_of(&bot, owner) else {
            return;
        };
        let attached = attach_active(&bot, &state);
        let mut inner = state.inner.lock();
        let refilled = inner
            .registry
            .chambers
            .iter()
            .any(|c| c.owner == owner && c.is_at(trapdoor, Some(&dim)));
        if inner.online_since.is_some() && inner.session_id == session && !refilled {
            tell_prio(
                &bot,
                &mut inner,
                attached,
                (&name, &text, false),
                request::PRIO_NORMAL,
            );
        }
    });
}

/// A chat pull this soon after the player's last one ended is ignored: a
/// line sent or delivered twice must not pull a second chamber.
const PULL_LOCKOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The admin sets the base name (`off` or nothing clears it); kept across
/// restarts.
fn set_base_name(
    state: &State,
    inner: &mut crate::Guard<'_>,
    text: &str,
) -> Result<Option<String>, api::BaseNameError> {
    let name = station::parse_name(text).map_err(|()| api::BaseNameError::Invalid)?;
    let value = serde_json::Value::String(name.clone().unwrap_or_default());
    settings::set_value(state, inner, "base_name", value).map_err(|e| {
        eprintln!("can't set the base name: {e}");
        api::BaseNameError::Save
    })?;
    println!("base name: {}", name.as_deref().unwrap_or("off"));
    Ok(name)
}

/// Whether a public pull names one of `owner`'s chambers here. In public
/// chat a pull needs a name: every bot on the server reads the same line.
fn public_pull_named(
    registry: &Registry,
    owner: Uuid,
    label: Option<&str>,
    (from, dimension): (BlockPos, Option<&str>),
) -> bool {
    label.is_some_and(|l| registry.choose(owner, Some(l), from, dimension).is_some())
}

/// Whether a request with `label` means the held job at `held`: no label,
/// or a word that names none of the player's chambers (the hold already
/// picked one), or a label whose chamber is the held one.
fn label_fits_held(
    registry: &Registry,
    player: Uuid,
    label: Option<&str>,
    (from, dimension): (BlockPos, Option<&str>),
    held: BlockPos,
) -> bool {
    label.is_none_or(|l| {
        registry
            .choose(player, Some(l), from, dimension)
            .is_none_or(|c| c.trapdoor == held)
    })
}

/// A chat line the bot sent itself: its UUID, or its own name.
fn is_own_line(sender: Option<Uuid>, name: &str, (uuid, own): (Uuid, &str)) -> bool {
    sender == Some(uuid) || name == own
}

/// Say in the log why a command got no answer (at most once a minute per
/// player), so an admin can see what's wrong without a reply in game.
fn log_ignored(name: &str, why: &str) {
    if throttled_once(name) {
        println!("ignored a command from {name}: {why}");
    }
}

/// True at most once a minute per key (for log lines).
fn throttled_once(key: &str) -> bool {
    static SEEN: std::sync::Mutex<Option<HashMap<String, std::time::Instant>>> =
        std::sync::Mutex::new(None);
    let mut seen = SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let seen = seen.get_or_insert_with(HashMap::new);
    let now = std::time::Instant::now();
    if seen
        .get(key)
        .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(60))
    {
        return false;
    }
    if seen.len() > 500 {
        seen.clear();
    }
    seen.insert(key.to_owned(), now);
    true
}

fn on_chat(bot: &Client, state: &State, chat: &ChatPacket, text: &str) {
    let cfg = state.cfg();
    let words = &cfg.chat.commands;
    let strict = cfg.chat.strict;
    let (name, content, public) = chat::split(chat);
    let Some(name) = name else {
        if matches!(chat, ChatPacket::System(_))
            && unknown_whisper(&content, words)
            && throttled_once("unknown format")
        {
            let start: String = content.chars().take(80).collect();
            println!("ignored a whisper in a format I don't know: {start}");
        }
        return;
    };
    // parse before reading bot ECS components (most chat lines aren't commands)
    let cmd_text = if public {
        match cfg.chat.public_command(&content) {
            Some(command) => command,
            None => {
                if !cfg.chat.public_commands && request::parse(&content, words, strict).is_some() {
                    log_ignored(
                        &name,
                        "it was said in public chat and public commands are off (chat.public_commands)",
                    );
                }
                return;
            }
        }
    } else {
        content.as_str()
    };
    let Some(cmd) = request::parse(cmd_text, words, strict) else {
        return;
    };
    // the bot's own lines echoed back: nothing to log or answer
    if is_own_line(chat.sender_uuid(), &name, (bot.uuid(), &bot.username())) {
        return;
    }
    // public chat is for pulling: naming and forgetting chambers are
    // whisper commands (a stray "set"/"name" line must not change anything)
    if public && !matches!(cmd, Command::Pull(_)) {
        log_ignored(&name, "label and forget only work by whisper");
        return;
    }
    // in public chat only what the server sends as a player's own chat (with
    // their UUID) counts: system and plugin messages can show any name.
    // Unless public_system_chat is on (2b2t, like Pearl+): then a plain
    // "<Name> text" line counts, the name looked up in the tab list
    let system_public = public && !matches!(chat, ChatPacket::Player(_));
    if system_public && cfg.chat.system_sender(text) != Some(name.as_str()) {
        log_ignored(
            &name,
            if cfg.chat.public_system_chat {
                "a system message that isn't a plain \"<Name> text\" line"
            } else {
                "the server sent it as a system message, not as the player's own chat \
                 (chat.public_system_chat lets plain <Name> lines count)"
            },
        );
        return;
    }
    // unknown and non-whitelisted senders get no reply at all. A signed
    // message's name may be a display name (a prefix, other case): its UUID
    // says who sent it
    // the tab list is read in place, and the ECS lock let go at once
    let found = bot
        .component::<azalea::local_player::TabList>()
        .ok()
        .and_then(|tab| {
            let entries = tab
                .values()
                .map(|p| (p.profile.uuid, p.profile.name.as_str()));
            find_sender(chat.sender_uuid(), &name, entries)
        });
    let Some((uuid, name)) = found else {
        log_ignored(&name, "not in the tab list");
        return;
    };
    if uuid == bot.uuid() {
        return;
    }
    if public && !system_public && chat.sender_uuid() != Some(uuid) {
        log_ignored(&name, "the message's sender doesn't match the name");
        return;
    }
    if !state.whitelist.read().allows(uuid) {
        log_ignored(&name, "not on the bot's whitelist");
        return;
    }
    if visual::listed(&cfg.ignore, uuid, &name) {
        log_ignored(&name, "they are on the ignore list");
        return;
    }
    let from = bot.position().map(BlockPos::from).unwrap_or_default();
    let dimension = bot.world_name().ok().map(|w| w.to_string());
    let attached = attach_active(bot, state);
    let send = {
        let mut inner = state.inner.lock();
        dispatch_chat(
            &mut inner,
            &cfg,
            &state.hooks,
            attached,
            (uuid, &name),
            cmd,
            public,
            from,
            dimension.as_deref(),
            std::time::Instant::now(),
        )
    };
    if let Some(msg) = send {
        bot.chat(msg);
    }
}

/// Apply an authenticated, whitelisted chat command against `inner`, returning
/// a chat line ready to transmit immediately (if any).
#[allow(clippy::too_many_arguments)]
fn dispatch_chat(
    inner: &mut Inner,
    cfg: &Config,
    hooks: &Webhooks,
    attached: bool,
    (uuid, name): (Uuid, &str),
    mut cmd: Command,
    public: bool,
    from: BlockPos,
    dim: Option<&str>,
    now: std::time::Instant,
) -> Option<String> {
    let m = &cfg.chat.messages;
    // the base name means their nearest chamber here, unless one of theirs
    // is named that itself
    let mut base_pull = false;
    if let Command::Pull(Some(l)) = &cmd
        && station::is_base(inner.base_name.as_deref(), l)
    {
        base_pull = true;
        if inner.registry.choose(uuid, Some(l), from, dim).is_none() {
            cmd = Command::Pull(None);
        }
    }
    // in public chat, someone with no pearls here gets no answer: anyone
    // can say a command word there, and the replies would be spam
    if public && inner.registry.count_in(uuid, dim) == 0 {
        log_ignored(name, "said in public chat, and they have no pearls here");
        return None;
    }
    if let Command::Pull(label) = &cmd
        && public
        && !base_pull
        && !public_pull_named(&inner.registry, uuid, label.as_deref(), (from, dim))
    {
        log_ignored(
            name,
            "a public pull needs the base name or one of their chambers' names",
        );
        return None;
    }
    if matches!(cmd, Command::Pull(_))
        && inner
            .last_done
            .get(&uuid)
            .is_some_and(|t| now.saturating_duration_since(*t) < PULL_LOCKOUT)
    {
        log_ignored(name, "a pull of theirs ended just now");
        return None;
    }
    let (kind, answer) = match cmd {
        Command::Label(label) => match inner.registry.set_label(uuid, &label, dim) {
            Ok(()) => (
                "labelled",
                messages::fill(&m.labelled, &[("label", &label)]),
            ),
            Err(LabelError::Invalid) => ("refused", m.bad_label.clone()),
            Err(LabelError::NoChamber) => ("refused", m.no_chamber.clone()),
        },
        Command::Forget(label) => match inner.registry.forget(uuid, label.as_deref(), from, dim) {
            Some(c) => {
                let answer = m.forgot(c.label.as_deref());
                hooks.send(Hook::ChamberForgotten {
                    owner: uuid,
                    trapdoor: c.trapdoor,
                    label: c.label,
                    why: "forget",
                });
                ("forgot", answer)
            }
            None => ("refused", m.unknown_chamber.clone()),
        },
        Command::Pull(Some(label))
            if cfg.chat.unknown_label == chat::UnknownLabel::Refuse
                && inner
                    .registry
                    .choose(uuid, Some(&label), from, dim)
                    .is_none() =>
        {
            ("refused", m.unknown_chamber.clone())
        }
        Command::Pull(label) => {
            let player = (uuid, name.to_owned());
            let busy = usize::from(inner.busy);
            // the place in line (a running job counts), and whether it is
            // their own standby or armed pull that was fired
            let placed = if attached {
                Err(Refusal::Busy)
            } else if let Some(held) = held_job(inner, uuid, label.as_deref(), (from, dim)) {
                match held {
                    Ok((place, hold)) if hold.fire(public) => Ok((place, true)),
                    Ok(_) => Err(Refusal::Denied(request::Deny::AlreadyQueued)),
                    Err(refusal) => Err(refusal),
                }
            } else if inner.running() == Some(uuid) {
                Err(Refusal::Denied(request::Deny::AlreadyQueued))
            } else {
                let label = (label.as_deref(), cfg.chat.unknown_label);
                let (registry, queue) = (&inner.registry, &mut inner.queue);
                request_pull(registry, queue, player, label, (from, dim), None, public)
                    .map(|n| (n + busy, false))
            };
            let pulled_label = match placed {
                Ok((_, true)) => inner
                    .running_job
                    .as_ref()
                    .filter(|j| j.uuid == uuid)
                    .and_then(|j| j.label.clone())
                    .or_else(|| inner.queue.find(uuid).and_then(|(_, j)| j.label.clone())),
                Ok((_, false)) => inner.queue.last().and_then(|j| j.label.clone()),
                Err(_) => None,
            };
            if let Ok((place, false)) = placed {
                let job = inner.queue.last().cloned();
                inner.set_pull(uuid, job.as_ref(), "queued");
                hooks.send(Hook::PullQueued {
                    player: name.to_owned(),
                    uuid,
                    place,
                    via: if public { "public_chat" } else { "whisper" },
                });
            }
            // after this pull: the owner's other chambers here
            let left = inner.registry.count_in(uuid, dim);
            let left = m.left(left.saturating_sub(1));
            match placed {
                Ok((1, _)) => ("on_my_way", m.on_my_way_msg(pulled_label.as_deref(), &left)),
                Ok((place, _)) => (
                    "queued",
                    m.queued_msg(place, pulled_label.as_deref(), &left),
                ),
                Err(refusal) => ("refused", m.refusal(&refusal)),
            }
        }
    };
    // Every command reply, refusal, and notification goes strictly by /msg
    // (`<player>, pulled` in finish() is the only global reply on global pulls).
    if !answer.is_empty() && inner.replies.reply(uuid, kind, now) {
        // a refusal must reach the player even when the outbox is full
        let prio = if kind == "refused" {
            request::PRIO_OUTCOME
        } else {
            request::PRIO_ACK
        };
        let line = inner.chat.line(name, &answer, false);
        let tick = inner.tick;
        let sent = inner.outbox.send_prio(attached, tick, line, prio);
        if sent.is_none() && inner.outbox.new_dropped() {
            println!("too many replies waiting to go out: dropped one to {name}");
        }
        return sent;
    }
    None
}

/// Whether `owner` may save a pearl at `trapdoor` in `dimension`: always
/// where they have one already (the same spot in another world is another
/// chamber), else only under `limit` chambers (0 is no limit).
fn under_limit(
    registry: &Registry,
    owner: Uuid,
    (trapdoor, dimension): (BlockPos, Option<&str>),
    limit: usize,
) -> bool {
    let mine = registry.chambers.iter().filter(|c| c.owner == owner);
    limit == 0 || mine.clone().any(|c| c.is_at(trapdoor, dimension)) || mine.count() < limit
}

/// Pulled means the server removed the pearl next to us and its owner
/// stayed online: the chamber is empty. Every other outcome keeps it (an
/// owner who left took the pearl with them; the registry's sweep sees the
/// same thing). A pearl that never showed up can be dropped with `forget`.
/// `dimension` is the bot's (it pulls where it stands): the chamber at the
/// same spot in another world stays.
fn record_outcome(
    registry: &mut Registry,
    trapdoor: BlockPos,
    dimension: Option<&str>,
    outcome: Outcome,
) {
    if outcome == Outcome::Pulled {
        registry.used(trapdoor, dimension);
    }
}

/// Record the current names of the API's users that are in the tab list.
/// Holds one entry per user (a renamed user's old name is dropped).
fn remember_names<'a>(
    known: &mut HashMap<String, Uuid>,
    users: &HashMap<Uuid, String>,
    name_of: impl Fn(Uuid) -> Option<&'a str>,
) {
    for &u in users.keys() {
        let Some(name) = name_of(u) else { continue };
        if known
            .iter()
            .any(|(k, v)| *v == u && k.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let key = name.to_ascii_lowercase();
        known.retain(|_, v| *v != u);
        known.insert(key, u);
    }
}

/// Start the HTTP API once, if it's enabled.
fn start_api(bot: &Client, state: &State) {
    let api = &state.cfg().api;
    if !api.enabled || std::mem::replace(&mut state.inner.lock().api_started, true) {
        return;
    }
    let auth = Arc::new(api::Auth {
        users: api.users.clone(),
        admin_password: api.admin_password.clone(),
        peer_password: api.peer_password.clone(),
        whitelist: state.whitelist.clone(),
        lockout: Default::default(),
        acts: Default::default(),
    });
    let timeouts = Arc::new(api::Timeouts {
        read: Duration::from_secs(10),
        per_job: JOB_DEADLINE + ARM_WINDOW,
    });
    let backend = Arc::new(BotApi {
        bot: bot.clone(),
        state: state.clone(),
    });
    let backend: Arc<dyn api::Backend> = backend;
    let listeners = [
        (api.bind.clone(), api::Listener::Local),
        (api.peer_bind.clone(), api::Listener::Peer),
    ];
    for (bind, listener) in listeners.into_iter().filter(|(b, _)| !b.is_empty()) {
        let (auth, backend, timeouts) = (auth.clone(), backend.clone(), timeouts.clone());
        tokio::spawn(async move {
            // the Tailscale address may come up after the bot starts: retry
            let mut wait = Duration::from_secs(2);
            loop {
                let (a, b, t) = (auth.clone(), backend.clone(), timeouts.clone());
                if let Err(e) = api::serve(&bind, a, b, t, listener).await {
                    eprintln!("the API on {bind}: {e}; retrying in {}s", wait.as_secs());
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
        });
    }
}

/// Ends a chambers write: clears `saving` and, unless the write finished,
/// marks the chambers dirty again, even if the write panicked.
///
/// Made as soon as `saving` is set, and owning the state, so nothing between
/// that and the write can leave `saving` set.
struct SaveGuard {
    inner: Arc<Mutex<Inner>>,
    done: bool,
}

impl SaveGuard {
    fn new(inner: Arc<Mutex<Inner>>) -> Self {
        Self { inner, done: false }
    }
}

impl Drop for SaveGuard {
    fn drop(&mut self) {
        let mut inner = self.inner.lock();
        inner.saving = false;
        if !self.done {
            inner.registry.mark_dirty();
        }
    }
}

/// Run a chambers write; true if it worked.
fn run_save(mut guard: SaveGuard, write: impl FnOnce() -> std::io::Result<()>) -> bool {
    match write() {
        Ok(()) => {
            guard.done = true;
            true
        }
        Err(e) => {
            eprintln!("couldn't save chambers: {e}");
            false
        }
    }
}

/// Clears `busy` however the job ends, panics included (an API caller still
/// waiting then gets an error instead of hanging).
struct BusyGuard(Arc<Mutex<Inner>>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        let mut inner = self.0.lock();
        inner.busy = false;
        if let Some(job) = inner.running_job.take() {
            inner.waiters.remove(&job.uuid);
        }
    }
}

/// How far home may be from the bot's spot, or from a chamber.
const HOME_MAX: i32 = 100;
